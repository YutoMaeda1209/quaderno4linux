//! 端末の文書を操作する MCP (Model Context Protocol) サーバー。
//!
//! `quaderno4linux mcp [--connect <address>]` で起動し、標準入出力で JSON-RPC 2.0 のメッセージ
//! (1 行に 1 つ) をやり取りする。標準出力はプロトコル専用なので、ログは標準エラー出力とログファイル
//! にだけ出す。端末には最初のツールの呼び出しで接続し、通信に失敗したら次の呼び出しで接続し直す。
//! 端末を探すために Bluetooth PAN でつないだ場合は、終了するときに切断する。

use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use quaderno_core::bluetooth::{self, BluetoothDevice};
use quaderno_core::usb::{self, UsbNetMode};
use quaderno_core::{
    CredentialStore, DeviceAddress, DeviceClient, Entry, Error, ROOT_FOLDER_ID, Transport, format_size, no_progress,
};
use serde_json::{Value, json};

/// 対応するプロトコルのバージョン (新しい順)。
const PROTOCOL_VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];

/// 端末上のルートフォルダの名前。パスはこの名前から始まる。
const ROOT_NAME: &str = "Document";

const INSTRUCTIONS: &str = "富士通 QUADERNO (電子ペーパー端末) の文書を操作します。\
端末上のパスは `Document/Notes/a.pdf` のように、ルートフォルダ `Document` から `/` で区切って指定します \
(`Document/` は省略できます)。端末に保存できる文書は PDF だけです。\
文書の内容を読むときは download でローカルに保存してから、そのファイルを読んでください。";

/// `quaderno4linux mcp` の本体。標準入力が閉じるまで要求に応答する。
pub fn run(address: Option<String>) -> Result<()> {
    let mut server = Server::new(address);
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout().lock();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        if let Some(response) = server.handle_line(&line) {
            writeln!(stdout, "{response}")?;
            stdout.flush()?;
        }
    }
    if let Some(dev) = server.bt_link.take() {
        bluetooth::disconnect_pan(&dev);
    }
    Ok(())
}

struct Server {
    /// `--connect` で指定したアドレス。なければ検索する。
    address: Option<String>,
    client: Option<Arc<DeviceClient>>,
    /// このサーバーが確立した Bluetooth PAN のリンク。
    bt_link: Option<BluetoothDevice>,
    protocol_version: &'static str,
}

impl Server {
    fn new(address: Option<String>) -> Self {
        Self { address, client: None, bt_link: None, protocol_version: PROTOCOL_VERSIONS[0] }
    }

    /// 1 行のメッセージを処理し、返す応答 (通知には返さない) を返す。
    fn handle_line(&mut self, line: &str) -> Option<Value> {
        let message: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(e) => return Some(error_response(Value::Null, -32700, &format!("Parse error: {e}"))),
        };
        let method = message.get("method").and_then(Value::as_str);
        let Some(id) = message.get("id").cloned() else {
            // 通知 (`notifications/initialized` など) と、クライアントからの応答には返さない。
            return None;
        };
        let Some(method) = method else {
            return Some(error_response(id, -32600, "Invalid Request"));
        };
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        let result = match method {
            "initialize" => Ok(self.initialize(&params)),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": tools() })),
            "tools/call" => self.call_tool(&params),
            _ => return Some(error_response(id, -32601, &format!("Method not found: {method}"))),
        };
        Some(match result {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err(e) => error_response(id, -32602, &format!("{e:#}")),
        })
    }

    fn initialize(&mut self, params: &Value) -> Value {
        let requested = params.get("protocolVersion").and_then(Value::as_str);
        self.protocol_version =
            PROTOCOL_VERSIONS.into_iter().find(|v| Some(*v) == requested).unwrap_or(PROTOCOL_VERSIONS[0]);
        json!({
            "protocolVersion": self.protocol_version,
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "quaderno4linux", "version": env!("CARGO_PKG_VERSION") },
            "instructions": INSTRUCTIONS,
        })
    }

    /// `tools/call`。ツールの実行に失敗したときはプロトコルのエラーではなく、`isError` の結果を返す。
    fn call_tool(&mut self, params: &Value) -> Result<Value> {
        let name = params.get("name").and_then(Value::as_str).context("name がありません")?;
        if !tools().iter().any(|t| t["name"] == name) {
            bail!("不明なツールです: {name}");
        }
        let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
        let result = self.client().and_then(|client| {
            let result = run_tool(&client, name, &args);
            if let Err(e) = &result
                && is_connection_error(e)
            {
                // 端末が離れた (スタンバイ、USB を抜いたなど) なら、次の呼び出しで接続し直す。
                self.client = None;
            }
            result
        });
        Ok(match result {
            Ok(text) => json!({ "content": [{ "type": "text", "text": text }], "isError": false }),
            Err(e) => {
                log::warn!("{name} に失敗しました: {e:#}");
                json!({ "content": [{ "type": "text", "text": format!("{e:#}") }], "isError": true })
            }
        })
    }

    fn client(&mut self) -> Result<Arc<DeviceClient>> {
        if let Some(client) = &self.client {
            return Ok(client.clone());
        }
        let credentials = CredentialStore::default_location()
            .load()?
            .context("端末とペアリングしていません。先に Quaderno4Linux のアプリで端末とペアリングしてください")?;
        let addr = match &self.address {
            Some(a) => DeviceAddress::parse(a)?,
            None => self.find_device()?,
        };
        log::info!("{addr} に接続します");
        let client = Arc::new(DeviceClient::connect(addr, credentials)?);
        self.client = Some(client.clone());
        Ok(client)
    }

    /// ネットワーク (USB、Wi-Fi、Bluetooth PAN) 上の端末を探す。見つからなければ、USB で接続された
    /// 端末を USB Ethernet モードに切り替えるか、ペアリング済みの端末と Bluetooth PAN でつなぐ。
    fn find_device(&mut self) -> Result<DeviceAddress> {
        let found = quaderno_core::discover(Duration::from_millis(2500));
        if let Some(device) = found.iter().min_by_key(|d| d.transport) {
            log::info!("{} ({}) が見つかりました", device.name(), device.transport.label());
            return Ok(device.address);
        }
        let state = usb::scan();
        if !state.serial_ports.is_empty() || !state.interfaces.is_empty() {
            return find_usb_device();
        }
        let devices = bluetooth::paired_devices().unwrap_or_else(|e| {
            log::info!("{e}");
            Vec::new()
        });
        let Some(dev) = devices.into_iter().find(BluetoothDevice::is_quaderno) else {
            bail!(
                "端末が見つかりません。端末を USB で接続するか、同じネットワークにつなぐか、Bluetooth でペアリングしてください。アドレスは `--connect` でも指定できます"
            );
        };
        log::info!("Bluetooth ({}) で接続します", dev.name);
        let iface = bluetooth::connect_pan(&dev)?;
        match bluetooth::locate_device(&iface) {
            Ok(addr) => {
                self.bt_link = Some(dev);
                Ok(addr)
            }
            Err(e) => {
                bluetooth::disconnect_pan(&dev);
                Err(e.into())
            }
        }
    }
}

/// USB で接続された端末を USB Ethernet モードに切り替えて探す。
fn find_usb_device() -> Result<DeviceAddress> {
    usb::ensure_ethernet(UsbNetMode::Rndis, Duration::from_secs(15))?;
    // インターフェースが有効になってから、リンクローカルアドレスが使えるまで少しかかる。
    for _ in 0..6 {
        let found = quaderno_core::discover(Duration::from_millis(1500));
        if let Some(device) = found.iter().find(|d| d.transport == Transport::Usb) {
            log::info!("{} (USB) が見つかりました", device.name());
            return Ok(device.address);
        }
    }
    bail!("USB で接続した端末が応答しません")
}

fn error_response(id: Value, code: i32, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

fn is_connection_error(e: &anyhow::Error) -> bool {
    matches!(e.downcast_ref::<Error>(), Some(Error::Http(_) | Error::Auth(_)))
}

// ----- ツール ---------------------------------------------------------------

fn tools() -> Vec<Value> {
    let path = json!({ "type": "string", "description": "端末上のパス (例: `Document/Notes/a.pdf`)" });
    let folder = json!({ "type": "string", "description": "端末上のフォルダのパス (例: `Document/Notes`)" });
    vec![
        json!({
            "name": "device_info",
            "title": "端末の情報",
            "description": "接続している端末の名前、ファームウェアのバージョン、バッテリー残量、ストレージの空き容量を返します。",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": { "readOnlyHint": true },
        }),
        json!({
            "name": "list",
            "title": "フォルダの中身の一覧",
            "description": "フォルダの中の文書とフォルダを一覧します。各項目のパス、種類、大きさ、ページ数、更新日時を JSON で返します。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "フォルダのパス。省略するとルート (`Document`)" },
                    "recursive": { "type": "boolean", "description": "サブフォルダの中身も含める (既定は false)" },
                },
            },
            "annotations": { "readOnlyHint": true },
        }),
        json!({
            "name": "download",
            "title": "ダウンロード",
            "description": "文書、またはフォルダ全体をローカルのディレクトリにダウンロードし、保存したパスを返します。同じ名前のファイルは上書きします。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": path,
                    "local_dir": { "type": "string", "description": "保存先のローカルのディレクトリ (絶対パス)。なければ作成する" },
                },
                "required": ["path", "local_dir"],
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false },
        }),
        json!({
            "name": "upload",
            "title": "アップロード",
            "description": "ローカルの PDF ファイル、またはディレクトリ全体を端末のフォルダにアップロードします。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "local_path": { "type": "string", "description": "アップロードするローカルのファイルかディレクトリ (絶対パス)" },
                    "folder": { "type": "string", "description": "アップロード先の端末上のフォルダ。省略するとルート (`Document`)" },
                },
                "required": ["local_path"],
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false },
        }),
        json!({
            "name": "create_folder",
            "title": "フォルダの作成",
            "description": "端末にフォルダを作成します。親フォルダは先に存在している必要があります。",
            "inputSchema": {
                "type": "object",
                "properties": { "path": { "type": "string", "description": "作成するフォルダのパス (例: `Document/Notes/2026`)" } },
                "required": ["path"],
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false },
        }),
        json!({
            "name": "rename",
            "title": "名前の変更",
            "description": "文書またはフォルダの名前を変更します (フォルダは移動しません)。",
            "inputSchema": {
                "type": "object",
                "properties": { "path": path, "new_name": { "type": "string", "description": "新しい名前 (`/` は使えない)" } },
                "required": ["path", "new_name"],
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false },
        }),
        json!({
            "name": "move",
            "title": "移動",
            "description": "文書またはフォルダを別のフォルダに (名前はそのままで) 移動します。",
            "inputSchema": {
                "type": "object",
                "properties": { "path": path, "dest_folder": folder },
                "required": ["path", "dest_folder"],
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false },
        }),
        json!({
            "name": "copy",
            "title": "コピー",
            "description": "文書またはフォルダ (中身ごと) を別のフォルダにコピーします。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": path,
                    "dest_folder": folder,
                    "new_name": { "type": "string", "description": "コピーの名前。省略すると元と同じ名前" },
                },
                "required": ["path", "dest_folder"],
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false },
        }),
        json!({
            "name": "delete",
            "title": "削除",
            "description": "文書、またはフォルダを中身ごと削除します。端末にはごみ箱がないので、元に戻せません。",
            "inputSchema": { "type": "object", "properties": { "path": path }, "required": ["path"] },
            "annotations": { "readOnlyHint": false, "destructiveHint": true },
        }),
    ]
}

/// ツールを実行し、結果の文章を返す。
fn run_tool(client: &DeviceClient, name: &str, args: &Value) -> Result<String> {
    match name {
        "device_info" => {
            let info = quaderno_core::device_information(client.address(), Duration::from_secs(5)).unwrap_or_default();
            let battery = client.battery()?;
            let storage = client.storage()?;
            let info = json!({
                "name": info.display_name(),
                "address": client.address().to_string(),
                "firmware_version": client.firmware_version()?,
                "battery_percent": battery.level,
                "battery_plugged": battery.plugged,
                "storage_capacity": storage.capacity.map(format_size),
                "storage_available": storage.available.map(format_size),
            });
            Ok(serde_json::to_string_pretty(&info)?)
        }
        "list" => {
            let folder = folder_id(client, opt_str(args, "path").unwrap_or(ROOT_NAME))?;
            let entries = if args.get("recursive").and_then(Value::as_bool).unwrap_or(false) {
                client.walk(&folder)?
            } else {
                client.list_folder(&folder)?
            };
            let list: Vec<Value> = entries.iter().map(entry_json).collect();
            Ok(serde_json::to_string_pretty(&list)?)
        }
        "download" => {
            let entry = resolve(client, str_arg(args, "path")?)?;
            let dir = local_path(str_arg(args, "local_dir")?)?;
            std::fs::create_dir_all(&dir).with_context(|| format!("{} を作成できません", dir.display()))?;
            let saved = client.download_entry(&entry, &dir, &no_progress())?;
            Ok(format!("{} を {} に保存しました", entry.entry_path, saved.display()))
        }
        "upload" => {
            let local = local_path(str_arg(args, "local_path")?)?;
            let folder_path = normalize(opt_str(args, "folder").unwrap_or(ROOT_NAME))?;
            let folder = folder_id(client, &folder_path)?;
            if local.is_dir() {
                client.upload_dir(&local, &folder, &no_progress())?;
            } else if local.is_file() {
                if !local.extension().is_some_and(|e| e.eq_ignore_ascii_case("pdf")) {
                    bail!("端末に保存できるのは PDF だけです: {}", local.display());
                }
                client.upload_file(&local, &folder, &no_progress())?;
            } else {
                bail!("{} が見つかりません", local.display());
            }
            let name = local.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            Ok(format!("{} を {folder_path}/{name} にアップロードしました", local.display()))
        }
        "create_folder" => {
            let path = normalize(str_arg(args, "path")?)?;
            let (parent, name) = path.rsplit_once('/').context("ルートフォルダは作成できません")?;
            client.create_folder(&folder_id(client, parent)?, name)?;
            Ok(format!("{path} を作成しました"))
        }
        "rename" => {
            let entry = resolve(client, str_arg(args, "path")?)?;
            let new_name = str_arg(args, "new_name")?;
            if new_name.is_empty() || new_name.contains('/') {
                bail!("名前が不正です: {new_name}");
            }
            client.rename(&entry, new_name)?;
            Ok(format!("{} の名前を {new_name} に変更しました", entry.entry_path))
        }
        "move" => {
            let entry = resolve(client, str_arg(args, "path")?)?;
            let dest = normalize(str_arg(args, "dest_folder")?)?;
            client.move_to(&entry, &folder_id(client, &dest)?)?;
            Ok(format!("{} を {dest} に移動しました", entry.entry_path))
        }
        "copy" => {
            let entry = resolve(client, str_arg(args, "path")?)?;
            let dest = normalize(str_arg(args, "dest_folder")?)?;
            let new_name = opt_str(args, "new_name");
            client.copy_to(&entry, &folder_id(client, &dest)?, new_name)?;
            Ok(format!("{} を {dest}/{} にコピーしました", entry.entry_path, new_name.unwrap_or(&entry.entry_name)))
        }
        "delete" => {
            let entry = resolve(client, str_arg(args, "path")?)?;
            client.delete(&entry)?;
            Ok(format!("{} を削除しました", entry.entry_path))
        }
        _ => Err(anyhow!("不明なツールです: {name}")),
    }
}

fn opt_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn str_arg<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    opt_str(args, key).with_context(|| format!("引数 {key} がありません"))
}

/// `Notes/a.pdf`、`/Notes/a.pdf`、`Document/Notes/a.pdf` を `Document/Notes/a.pdf` にそろえる。
fn normalize(path: &str) -> Result<String> {
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty() && *p != ".").collect();
    if parts.contains(&"..") {
        bail!("パスに .. は使えません: {path}");
    }
    let parts = match parts.split_first() {
        Some((&ROOT_NAME, rest)) => rest,
        _ => &parts[..],
    };
    Ok(std::iter::once(ROOT_NAME).chain(parts.iter().copied()).collect::<Vec<_>>().join("/"))
}

fn resolve(client: &DeviceClient, path: &str) -> Result<Entry> {
    let path = normalize(path)?;
    if path == ROOT_NAME {
        bail!("ルートフォルダ ({ROOT_NAME}) は操作できません");
    }
    client.resolve_path(&path).map_err(|e| match e.status() {
        Some(404) => anyhow!("{path} が見つかりません"),
        _ => e.into(),
    })
}

/// フォルダのパスをフォルダの ID にする。
fn folder_id(client: &DeviceClient, path: &str) -> Result<String> {
    if normalize(path)? == ROOT_NAME {
        return Ok(ROOT_FOLDER_ID.into());
    }
    let entry = resolve(client, path)?;
    if !entry.is_folder() {
        bail!("{} はフォルダではありません", entry.entry_path);
    }
    Ok(entry.entry_id)
}

fn local_path(path: &str) -> Result<PathBuf> {
    let path = match path.strip_prefix("~/") {
        Some(rest) => dirs::home_dir().context("ホームディレクトリがわかりません")?.join(rest),
        None => PathBuf::from(path),
    };
    if !path.is_absolute() {
        bail!("ローカルのパスは絶対パスで指定してください: {}", path.display());
    }
    Ok(path)
}

fn entry_json(entry: &Entry) -> Value {
    let mut v = json!({
        "path": entry.entry_path,
        "type": if entry.is_folder() { "folder" } else { "document" },
    });
    if let Some(size) = entry.file_size {
        v["size"] = json!(size);
    }
    if let Some(pages) = entry.total_page {
        v["pages"] = json!(pages);
    }
    if let Some(date) = entry.modified_date.as_ref().or(entry.created_date.as_ref()) {
        v["modified"] = json!(date);
    }
    v
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr};

    use quaderno_core::Registration;
    use quaderno_mock::MockDevice;

    use super::*;

    fn read(path: &std::path::Path) -> Vec<u8> {
        std::fs::read(path).unwrap()
    }

    #[test]
    fn normalize_paths() {
        assert_eq!(normalize("").unwrap(), "Document");
        assert_eq!(normalize("/").unwrap(), "Document");
        assert_eq!(normalize("Document").unwrap(), "Document");
        assert_eq!(normalize("Notes/a.pdf").unwrap(), "Document/Notes/a.pdf");
        assert_eq!(normalize("/Document/Notes/").unwrap(), "Document/Notes");
        assert_eq!(normalize("./Notes//a.pdf").unwrap(), "Document/Notes/a.pdf");
        assert!(normalize("Notes/../a.pdf").is_err());
    }

    fn call(server: &mut Server, id: u64, name: &str, arguments: Value) -> (bool, String) {
        let request = json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": { "name": name, "arguments": arguments },
        });
        let response = server.handle_line(&request.to_string()).expect("response");
        assert_eq!(response["id"], id);
        let result = &response["result"];
        (result["isError"].as_bool().unwrap(), result["content"][0]["text"].as_str().unwrap().to_string())
    }

    #[test]
    fn protocol_and_tools() {
        // ほかの E2E テストと干渉しないアドレスを使う。
        let ip = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 4));
        let device = MockDevice::start(ip, "55667788").expect("start mock");
        let addr = DeviceAddress::new(ip, 0);
        let creds = Registration::start(&addr).unwrap().finish("55667788").expect("pairing");
        let notes = device.add_folder(ROOT_FOLDER_ID, "Notes");
        device.add_document(&notes, "a.pdf", b"%PDF a");

        let mut server = Server::new(None);
        server.client = Some(Arc::new(DeviceClient::connect(addr, creds).expect("auth")));

        let init = json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": { "protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": { "name": "t", "version": "0" } } });
        let response = server.handle_line(&init.to_string()).unwrap();
        assert_eq!(response["result"]["protocolVersion"], "2025-03-26");
        assert!(server.handle_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).is_none());
        let response = server.handle_line(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#).unwrap();
        assert_eq!(response["result"]["tools"].as_array().unwrap().len(), tools().len());
        let response = server.handle_line(r#"{"jsonrpc":"2.0","id":3,"method":"nope"}"#).unwrap();
        assert_eq!(response["error"]["code"], -32601);
        assert_eq!(server.handle_line("{").unwrap()["error"]["code"], -32700);

        let (err, text) = call(&mut server, 10, "list", json!({ "recursive": true }));
        assert!(!err, "{text}");
        let list: Vec<Value> = serde_json::from_str(&text).unwrap();
        let paths: Vec<&str> = list.iter().map(|e| e["path"].as_str().unwrap()).collect();
        assert_eq!(paths, ["Document/Notes", "Document/Notes/a.pdf"]);

        assert!(!call(&mut server, 11, "create_folder", json!({ "path": "Notes/2026" })).0);
        assert!(!call(&mut server, 12, "copy", json!({ "path": "Notes/a.pdf", "dest_folder": "Notes/2026" })).0);
        assert!(!call(&mut server, 13, "rename", json!({ "path": "Notes/a.pdf", "new_name": "b.pdf" })).0);
        assert!(!call(&mut server, 14, "move", json!({ "path": "Notes/b.pdf", "dest_folder": "/" })).0);

        let tmp = tempfile::tempdir().unwrap();
        let local = tmp.path().join("up.pdf");
        std::fs::write(&local, b"%PDF up").unwrap();
        let (err, text) = call(&mut server, 15, "upload", json!({ "local_path": local, "folder": "Notes" }));
        assert!(!err, "{text}");
        let (err, text) = call(&mut server, 16, "upload", json!({ "local_path": tmp.path().join("missing.pdf") }));
        assert!(err && text.contains("見つかりません"), "{text}");

        let out = tmp.path().join("out");
        let (err, text) = call(&mut server, 17, "download", json!({ "path": "Document/Notes", "local_dir": out }));
        assert!(!err, "{text}");
        assert_eq!(read(&out.join("Notes/2026/a.pdf")), b"%PDF a");
        assert_eq!(read(&out.join("Notes/up.pdf")), b"%PDF up");

        assert!(!call(&mut server, 18, "delete", json!({ "path": "Notes/2026" })).0);
        let (err, text) = call(&mut server, 19, "delete", json!({ "path": "Notes/2026" }));
        assert!(err && text.contains("見つかりません"), "{text}");
        let (err, _) = call(&mut server, 20, "delete", json!({ "path": "Document" }));
        assert!(err);

        let mut docs: Vec<String> = device.documents().into_keys().collect();
        docs.sort();
        assert_eq!(docs, ["Document/Notes/up.pdf", "Document/b.pdf"]);
    }
}
