//! 端末の文書を操作する MCP (Model Context Protocol) サーバー。
//!
//! `quaderno4linux mcp [--connect <address>]` で起動し、標準入出力で MCP クライアントとやり取りする。
//! プロトコルは [rmcp](https://crates.io/crates/rmcp) で扱う。標準出力はプロトコル専用なので、ログは
//! 標準エラー出力とログファイルにだけ出す。端末には最初のツールの呼び出しで接続し、通信に失敗したら
//! 次の呼び出しで接続し直す。端末を探すために Bluetooth PAN でつないだ場合は、終了するときに切断する。

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use quaderno_core::bluetooth::{self, BluetoothDevice};
use quaderno_core::usb::{self, UsbNetMode};
use quaderno_core::{
    CredentialStore, DeviceAddress, DeviceClient, Entry, Error, ROOT_FOLDER_ID, Transport, format_size, no_progress,
};
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{Implementation, ServerCapabilities, ServerConfig};
use rmcp::{ServerHandler, ServiceExt, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

/// 端末上のルートフォルダの名前。パスはこの名前から始まる。
const ROOT_NAME: &str = "Document";

const INSTRUCTIONS: &str = "富士通 QUADERNO (電子ペーパー端末) の文書を操作します。\
端末上のパスは `Document/Notes/a.pdf` のように、ルートフォルダ `Document` から `/` で区切って指定します \
(`Document/` は省略できます)。端末に保存できる文書は PDF だけです。\
文書の内容を読むときは download でローカルに保存してから、そのファイルを読んでください。";

/// `quaderno4linux mcp` の本体。クライアントが標準入力を閉じるまで要求に応答する。
pub fn run(address: Option<String>) -> Result<()> {
    let device = Arc::new(Mutex::new(Device::new(address)));
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let result = runtime.block_on(async {
        let service = QuadernoServer::new(device.clone()).serve(rmcp::transport::stdio()).await?;
        service.waiting().await?;
        anyhow::Ok(())
    });
    // `DeviceClient` (reqwest の blocking クライアント) は非同期のコンテキストの外で破棄する。
    drop(runtime);
    device.lock().unwrap_or_else(PoisonError::into_inner).disconnect();
    result
}

// ----- 端末への接続 ---------------------------------------------------------

/// 端末への接続。通信はブロッキングなので、ツールの呼び出しごとに `spawn_blocking` の中で使う。
struct Device {
    /// `--connect` で指定したアドレス。なければ検索する。
    address: Option<String>,
    client: Option<Arc<DeviceClient>>,
    /// このサーバーが確立した Bluetooth PAN のリンク。
    bt_link: Option<BluetoothDevice>,
}

impl Device {
    fn new(address: Option<String>) -> Self {
        Self { address, client: None, bt_link: None }
    }

    /// 端末に接続して `f` を実行する。
    fn call(&mut self, f: impl FnOnce(&DeviceClient) -> Result<String>) -> Result<String> {
        let client = self.client()?;
        let result = f(&client);
        if let Err(e) = &result
            && matches!(e.downcast_ref::<Error>(), Some(Error::Http(_) | Error::Auth(_)))
        {
            // 端末が離れた (スタンバイ、USB を抜いたなど) なら、次の呼び出しで接続し直す。
            self.client = None;
        }
        result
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

    fn disconnect(&mut self) {
        self.client = None;
        if let Some(dev) = self.bt_link.take() {
            bluetooth::disconnect_pan(&dev);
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

// ----- ツール ---------------------------------------------------------------
//
// ツールと引数のドキュメントコメントは、そのままクライアントに渡す説明になる。

#[derive(Deserialize, JsonSchema)]
struct ListParams {
    /// フォルダのパス。省略するとルート (`Document`)
    path: Option<String>,
    /// サブフォルダの中身も含める (既定は false)
    recursive: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
struct DownloadParams {
    /// 端末上のパス (例: `Document/Notes/a.pdf`)
    path: String,
    /// 保存先のローカルのディレクトリ (絶対パス)。なければ作成する
    local_dir: String,
}

#[derive(Deserialize, JsonSchema)]
struct UploadParams {
    /// アップロードするローカルのファイルかディレクトリ (絶対パス)
    local_path: String,
    /// アップロード先の端末上のフォルダ。省略するとルート (`Document`)
    folder: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct PathParams {
    /// 端末上のパス (例: `Document/Notes/a.pdf`)
    path: String,
}

#[derive(Deserialize, JsonSchema)]
struct RenameParams {
    /// 端末上のパス (例: `Document/Notes/a.pdf`)
    path: String,
    /// 新しい名前 (`/` は使えない)
    new_name: String,
}

#[derive(Deserialize, JsonSchema)]
struct MoveParams {
    /// 端末上のパス (例: `Document/Notes/a.pdf`)
    path: String,
    /// 移動先の端末上のフォルダのパス (例: `Document/Notes`)
    dest_folder: String,
}

#[derive(Deserialize, JsonSchema)]
struct CopyParams {
    /// 端末上のパス (例: `Document/Notes/a.pdf`)
    path: String,
    /// コピー先の端末上のフォルダのパス (例: `Document/Notes`)
    dest_folder: String,
    /// コピーの名前。省略すると元と同じ名前
    new_name: Option<String>,
}

#[derive(Clone)]
struct QuadernoServer {
    device: Arc<Mutex<Device>>,
    tool_router: ToolRouter<Self>,
}

#[tool_router]
impl QuadernoServer {
    fn new(device: Arc<Mutex<Device>>) -> Self {
        Self { device, tool_router: Self::tool_router() }
    }

    /// バックグラウンドのスレッドで端末に接続して `f` を実行する。失敗はツールのエラー (`isError`)
    /// として返す。
    async fn run(
        &self,
        name: &str,
        f: impl FnOnce(&DeviceClient) -> Result<String> + Send + 'static,
    ) -> Result<String, String> {
        let device = self.device.clone();
        let result = tokio::task::spawn_blocking(move || device.lock().unwrap_or_else(PoisonError::into_inner).call(f))
            .await
            .unwrap_or_else(|e| Err(e.into()));
        result.map_err(|e| {
            log::warn!("{name} に失敗しました: {e:#}");
            format!("{e:#}")
        })
    }

    /// 接続している端末の名前、ファームウェアのバージョン、バッテリー残量、ストレージの空き容量を返します。
    #[tool(annotations(title = "端末の情報", read_only_hint = true))]
    async fn device_info(&self) -> Result<String, String> {
        self.run("device_info", device_info).await
    }

    /// フォルダの中の文書とフォルダを一覧します。各項目のパス、種類、大きさ、ページ数、更新日時を JSON で返します。
    #[tool(annotations(title = "フォルダの中身の一覧", read_only_hint = true))]
    async fn list(&self, params: Parameters<ListParams>) -> Result<String, String> {
        self.run("list", move |c| list(c, params.0)).await
    }

    /// 文書、またはフォルダ全体をローカルのディレクトリにダウンロードし、保存したパスを返します。同じ名前のファイルは上書きします。
    #[tool(annotations(title = "ダウンロード", read_only_hint = false, destructive_hint = false))]
    async fn download(&self, params: Parameters<DownloadParams>) -> Result<String, String> {
        self.run("download", move |c| download(c, params.0)).await
    }

    /// ローカルの PDF ファイル、またはディレクトリ全体を端末のフォルダにアップロードします。
    #[tool(annotations(title = "アップロード", read_only_hint = false, destructive_hint = false))]
    async fn upload(&self, params: Parameters<UploadParams>) -> Result<String, String> {
        self.run("upload", move |c| upload(c, params.0)).await
    }

    /// 端末にフォルダを作成します。親フォルダは先に存在している必要があります。
    #[tool(annotations(title = "フォルダの作成", read_only_hint = false, destructive_hint = false))]
    async fn create_folder(&self, params: Parameters<PathParams>) -> Result<String, String> {
        self.run("create_folder", move |c| create_folder(c, params.0)).await
    }

    /// 文書またはフォルダの名前を変更します (フォルダは移動しません)。
    #[tool(annotations(title = "名前の変更", read_only_hint = false, destructive_hint = false))]
    async fn rename(&self, params: Parameters<RenameParams>) -> Result<String, String> {
        self.run("rename", move |c| rename(c, params.0)).await
    }

    /// 文書またはフォルダを別のフォルダに (名前はそのままで) 移動します。
    #[tool(name = "move", annotations(title = "移動", read_only_hint = false, destructive_hint = false))]
    async fn move_entry(&self, params: Parameters<MoveParams>) -> Result<String, String> {
        self.run("move", move |c| move_entry(c, params.0)).await
    }

    /// 文書またはフォルダ (中身ごと) を別のフォルダにコピーします。
    #[tool(annotations(title = "コピー", read_only_hint = false, destructive_hint = false))]
    async fn copy(&self, params: Parameters<CopyParams>) -> Result<String, String> {
        self.run("copy", move |c| copy(c, params.0)).await
    }

    /// 文書、またはフォルダを中身ごと削除します。端末にはごみ箱がないので、元に戻せません。
    #[tool(annotations(title = "削除", read_only_hint = false, destructive_hint = true))]
    async fn delete(&self, params: Parameters<PathParams>) -> Result<String, String> {
        self.run("delete", move |c| delete(c, params.0)).await
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for QuadernoServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("quaderno4linux", env!("CARGO_PKG_VERSION")))
            .with_instructions(INSTRUCTIONS)
    }
}

fn device_info(client: &DeviceClient) -> Result<String> {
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

fn list(client: &DeviceClient, p: ListParams) -> Result<String> {
    let folder = folder_id(client, p.path.as_deref().unwrap_or(ROOT_NAME))?;
    let entries = if p.recursive.unwrap_or(false) { client.walk(&folder)? } else { client.list_folder(&folder)? };
    let list: Vec<Value> = entries.iter().map(entry_json).collect();
    Ok(serde_json::to_string_pretty(&list)?)
}

fn download(client: &DeviceClient, p: DownloadParams) -> Result<String> {
    let entry = resolve(client, &p.path)?;
    let dir = local_path(&p.local_dir)?;
    std::fs::create_dir_all(&dir).with_context(|| format!("{} を作成できません", dir.display()))?;
    let saved = client.download_entry(&entry, &dir, &no_progress())?;
    Ok(format!("{} を {} に保存しました", entry.entry_path, saved.display()))
}

fn upload(client: &DeviceClient, p: UploadParams) -> Result<String> {
    let local = local_path(&p.local_path)?;
    let folder_path = normalize(p.folder.as_deref().unwrap_or(ROOT_NAME))?;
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

fn create_folder(client: &DeviceClient, p: PathParams) -> Result<String> {
    let path = normalize(&p.path)?;
    let (parent, name) = path.rsplit_once('/').context("ルートフォルダは作成できません")?;
    client.create_folder(&folder_id(client, parent)?, name)?;
    Ok(format!("{path} を作成しました"))
}

fn rename(client: &DeviceClient, p: RenameParams) -> Result<String> {
    let entry = resolve(client, &p.path)?;
    if p.new_name.is_empty() || p.new_name.contains('/') {
        bail!("名前が不正です: {}", p.new_name);
    }
    client.rename(&entry, &p.new_name)?;
    Ok(format!("{} の名前を {} に変更しました", entry.entry_path, p.new_name))
}

fn move_entry(client: &DeviceClient, p: MoveParams) -> Result<String> {
    let entry = resolve(client, &p.path)?;
    let dest = normalize(&p.dest_folder)?;
    client.move_to(&entry, &folder_id(client, &dest)?)?;
    Ok(format!("{} を {dest} に移動しました", entry.entry_path))
}

fn copy(client: &DeviceClient, p: CopyParams) -> Result<String> {
    let entry = resolve(client, &p.path)?;
    let dest = normalize(&p.dest_folder)?;
    let new_name = p.new_name.as_deref().filter(|n| !n.is_empty());
    client.copy_to(&entry, &folder_id(client, &dest)?, new_name)?;
    Ok(format!("{} を {dest}/{} にコピーしました", entry.entry_path, new_name.unwrap_or(&entry.entry_name)))
}

fn delete(client: &DeviceClient, p: PathParams) -> Result<String> {
    let entry = resolve(client, &p.path)?;
    client.delete(&entry)?;
    Ok(format!("{} を削除しました", entry.entry_path))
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
        Some(404) => anyhow::anyhow!("{path} が見つかりません"),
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
    use rmcp::model::CallToolRequestParams;
    use rmcp::service::RunningService;
    use rmcp::{RoleClient, ServiceExt};

    use super::*;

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

    /// ツールを呼び、`(isError, 結果の文章)` を返す。
    async fn call(client: &RunningService<RoleClient, ()>, name: &'static str, args: Value) -> (bool, String) {
        let params = CallToolRequestParams::new(name).with_arguments(args.as_object().unwrap().clone());
        let result = client.call_tool(params).await.expect("call_tool");
        let text = result.content[0].as_text().expect("text").text.clone();
        (result.is_error.unwrap_or(false), text)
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

        // reqwest の blocking クライアントは非同期のコンテキストの外で作る。
        let mut connection = Device::new(None);
        connection.client = Some(Arc::new(DeviceClient::connect(addr, creds).expect("auth")));
        let connection = Arc::new(Mutex::new(connection));
        let tmp = tempfile::tempdir().unwrap();
        let local = tmp.path().join("up.pdf");
        std::fs::write(&local, b"%PDF up").unwrap();
        let out = tmp.path().join("out");

        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            let (server_io, client_io) = tokio::io::duplex(64 * 1024);
            let server = QuadernoServer::new(connection.clone());
            tokio::spawn(async move { server.serve(server_io).await.unwrap().waiting().await });
            let client = ().serve(client_io).await.expect("initialize");

            let info = client.peer_info().expect("server info");
            assert_eq!(info.server_info.as_ref().unwrap().name, "quaderno4linux");
            let tools = client.list_all_tools().await.unwrap();
            let mut names: Vec<&str> = tools.iter().map(|t| t.name.as_ref()).collect();
            names.sort();
            assert_eq!(
                names,
                ["copy", "create_folder", "delete", "device_info", "download", "list", "move", "rename", "upload"]
            );
            let delete = tools.iter().find(|t| t.name == "delete").unwrap();
            assert_eq!(delete.annotations.as_ref().unwrap().destructive_hint, Some(true));

            let (err, text) = call(&client, "list", json!({ "recursive": true })).await;
            assert!(!err, "{text}");
            let list: Vec<Value> = serde_json::from_str(&text).unwrap();
            let paths: Vec<&str> = list.iter().map(|e| e["path"].as_str().unwrap()).collect();
            assert_eq!(paths, ["Document/Notes", "Document/Notes/a.pdf"]);

            for (name, args) in [
                ("create_folder", json!({ "path": "Notes/2026" })),
                ("copy", json!({ "path": "Notes/a.pdf", "dest_folder": "Notes/2026" })),
                ("rename", json!({ "path": "Notes/a.pdf", "new_name": "b.pdf" })),
                ("move", json!({ "path": "Notes/b.pdf", "dest_folder": "/" })),
                ("upload", json!({ "local_path": local, "folder": "Notes" })),
                ("download", json!({ "path": "Document/Notes", "local_dir": out })),
                ("delete", json!({ "path": "Notes/2026" })),
            ] {
                let (err, text) = call(&client, name, args).await;
                assert!(!err, "{name}: {text}");
            }

            let (err, text) = call(&client, "upload", json!({ "local_path": tmp.path().join("missing.pdf") })).await;
            assert!(err && text.contains("見つかりません"), "{text}");
            let (err, text) = call(&client, "delete", json!({ "path": "Notes/2026" })).await;
            assert!(err && text.contains("見つかりません"), "{text}");
            assert!(call(&client, "delete", json!({ "path": "Document" })).await.0);

            client.cancel().await.unwrap();
        });
        drop(runtime);

        assert_eq!(std::fs::read(out.join("Notes/2026/a.pdf")).unwrap(), b"%PDF a");
        assert_eq!(std::fs::read(out.join("Notes/up.pdf")).unwrap(), b"%PDF up");
        let mut docs: Vec<String> = device.documents().into_keys().collect();
        docs.sort();
        assert_eq!(docs, ["Document/Notes/up.pdf", "Document/b.pdf"]);
    }
}
