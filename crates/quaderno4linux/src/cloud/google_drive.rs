//! Google Drive API (v3) を使う [`CloudStorage`] と、そのための OAuth 2.0 の認可。
//!
//! 利用者が Google アカウントと連携するだけで使えるよう、このアプリの「デスクトップ アプリ」の OAuth
//! クライアントをビルド時に埋め込む。デスクトップアプリのクライアントシークレットは配布物から取り出せ
//! るので秘密として扱えず、認可にはループバックアドレスへのリダイレクトと PKCE を使う
//! (<https://developers.google.com/identity/protocols/oauth2/native-app>)。OAuth 2.0 の処理は
//! `oauth2` クレートに任せ、ここではリダイレクトを受け取るだけにする。
//!
//! `drive.file` ではこのアプリが作ったファイルしか見えないので、Drive にある PDF は Google Picker で
//! 選んでもらい、同期先フォルダにコピーして同期の対象にする ([`GoogleDrive::import`])。デスクトップア
//! プリでは、認可のリクエストに `trigger_onepick=true` を付けると、同意のあとに Picker が開く
//! (<https://developers.google.com/workspace/drive/picker/guides/desktop-mobile-picker>)。

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use oauth2::basic::{BasicClient, BasicErrorResponse, BasicErrorResponseType};
use oauth2::{
    AuthUrl, AuthorizationCode, ClientId, ClientSecret, CsrfToken, EndpointNotSet, EndpointSet, PkceCodeChallenge,
    PkceCodeVerifier, RedirectUrl, RefreshToken, RequestTokenError, Scope, TokenResponse, TokenUrl,
};
use quaderno_core::Progress;
use reqwest::blocking::{Body, Client, RequestBuilder, Response};
use serde::Deserialize;
use serde_json::json;

use super::storage::{CloudEntry, CloudListing, CloudStorage};

const AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const API_URL: &str = "https://www.googleapis.com/drive/v3";
const UPLOAD_URL: &str = "https://www.googleapis.com/upload/drive/v3";
/// このアプリが作ったファイルだけを扱える権限。Drive 全体を読み書きできる `drive` は restricted スコー
/// プで、一般に公開するには毎年のセキュリティ評価が必要になる。そのため、Drive の画面などで同期先フォ
/// ルダに直接入れたファイルは見えない。
const SCOPE: &str = "https://www.googleapis.com/auth/drive.file";
const FOLDER_MIME: &str = "application/vnd.google-apps.folder";
const FILE_FIELDS: &str = "id,name,mimeType,size,md5Checksum,modifiedTime";
const API_TIMEOUT: Duration = Duration::from_secs(60);

/// 認可のエンドポイントとトークンのエンドポイントを設定した OAuth クライアント。
type GoogleClient = BasicClient<EndpointSet, EndpointNotSet, EndpointNotSet, EndpointNotSet, EndpointSet>;

/// OAuth クライアント。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OAuthClient {
    pub client_id: String,
    pub client_secret: String,
}

impl OAuthClient {
    /// ビルド時に環境変数 `QUADERNO_GOOGLE_CLIENT_ID` と `QUADERNO_GOOGLE_CLIENT_SECRET` で埋め込んだク
    /// ライアント。リリースのワークフローが GitHub の secret から渡す。
    pub fn built_in() -> Option<Self> {
        let value = |v: Option<&str>| v.filter(|s| !s.is_empty()).map(str::to_owned);
        Some(Self {
            client_id: value(option_env!("QUADERNO_GOOGLE_CLIENT_ID"))?,
            client_secret: value(option_env!("QUADERNO_GOOGLE_CLIENT_SECRET"))?,
        })
    }

    fn build(&self) -> Result<GoogleClient> {
        Ok(BasicClient::new(ClientId::new(self.client_id.clone()))
            .set_client_secret(ClientSecret::new(self.client_secret.clone()))
            .set_auth_uri(AuthUrl::new(AUTH_URL.into())?)
            .set_token_uri(TokenUrl::new(TOKEN_URL.into())?))
    }
}

/// 認可の結果。
pub struct Authorized {
    pub refresh_token: String,
    /// Picker で選ばれたファイルの ID。
    pub picked_file_ids: Vec<String>,
}

/// Google アカウントでの認可。[`Authorization::start`] で受け付けを始め、[`Authorization::url`] を
/// ブラウザで開いてもらい、[`Authorization::finish`] でリフレッシュトークンを受け取る。
pub struct Authorization {
    client: GoogleClient,
    listener: TcpListener,
    verifier: PkceCodeVerifier,
    state: CsrfToken,
    url: String,
}

impl Authorization {
    /// `pick` なら、同意のあとに Picker を開いて PDF を選んでもらう。
    pub fn start(client: OAuthClient, pick: bool) -> Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let redirect_uri = format!("http://127.0.0.1:{}", listener.local_addr()?.port());
        let client = client.build()?.set_redirect_uri(RedirectUrl::new(redirect_uri)?);
        let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
        let mut request = client
            .authorize_url(CsrfToken::new_random)
            .add_scope(Scope::new(SCOPE.into()))
            .set_pkce_challenge(challenge)
            // リフレッシュトークンを毎回受け取るため。Picker を開くのにも必要。
            .add_extra_param("access_type", "offline")
            .add_extra_param("prompt", "consent");
        if pick {
            request = request
                .add_extra_param("trigger_onepick", "true")
                .add_extra_param("allow_multiple", "true")
                .add_extra_param("mimetypes", "application/pdf");
        }
        let (url, state) = request.url();
        Ok(Self { client, listener, verifier, state, url: url.into() })
    }

    /// ブラウザで開いてもらう URL。
    pub fn url(&self) -> &str {
        &self.url
    }

    /// ブラウザからのリダイレクトを `timeout` まで待ち、リフレッシュトークンと Picker で選ばれたファイル
    /// を返す。
    pub fn finish(self, timeout: Duration) -> Result<Authorized> {
        self.listener.set_nonblocking(true)?;
        let deadline = Instant::now() + timeout;
        let redirect = loop {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    if let Some(redirect) = receive_redirect(stream, self.state.secret())? {
                        break redirect;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        bail!("時間内に Google アカウントへのアクセスが許可されませんでした");
                    }
                    std::thread::sleep(Duration::from_millis(200));
                }
                Err(e) => return Err(e.into()),
            }
        };
        let token = self
            .client
            .exchange_code(AuthorizationCode::new(redirect.code))
            .set_pkce_verifier(self.verifier)
            .request(&token_client()?)
            .map_err(token_error)?;
        let refresh_token = token.refresh_token().ok_or_else(|| anyhow!("リフレッシュトークンが返されませんでした"))?;
        Ok(Authorized { refresh_token: refresh_token.secret().clone(), picked_file_ids: redirect.picked_file_ids })
    }
}

/// 認可の結果のリダイレクトで受け取る値。
#[derive(Debug, PartialEq, Eq)]
struct Redirect {
    code: String,
    picked_file_ids: Vec<String>,
}

/// ブラウザからのリクエストを 1 つ受け取る。認可の結果のリダイレクトならその値を返し、それ以外
/// (favicon など) なら `None` を返す。
fn receive_redirect(mut stream: TcpStream, expected_state: &str) -> Result<Option<Redirect>> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    while !buf.windows(2).any(|w| w == b"\r\n") && buf.len() < 64 * 1024 {
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let request = String::from_utf8_lossy(&buf);
    let target = request.lines().next().and_then(|line| line.split(' ').nth(1)).unwrap_or_default();
    let Some(query) = target.strip_prefix("/?") else {
        respond(&mut stream, "404 Not Found", "")?;
        return Ok(None);
    };
    let params: HashMap<String, String> = query
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (decode_component(k), decode_component(v)))
        .collect();
    if params.get("state").map(String::as_str) != Some(expected_state) {
        respond(&mut stream, "400 Bad Request", "認可の応答が正しくありません。アプリからやり直してください。")?;
        bail!("認可の応答の state が一致しません");
    }
    if let Some(error) = params.get("error") {
        respond(&mut stream, "200 OK", "アクセスが許可されませんでした。このタブを閉じてください。")?;
        bail!("Google アカウントへのアクセスが許可されませんでした ({error})");
    }
    let code = params.get("code").cloned().ok_or_else(|| anyhow!("認可コードが返されませんでした"))?;
    let picked_file_ids = params
        .get("picked_file_ids")
        .map(|ids| ids.split(',').filter(|id| !id.is_empty()).map(str::to_owned).collect())
        .unwrap_or_default();
    respond(&mut stream, "200 OK", "Quaderno4Linux に戻ってください。このタブは閉じて構いません。")?;
    Ok(Some(Redirect { code, picked_file_ids }))
}

fn respond(stream: &mut TcpStream, status: &str, message: &str) -> Result<()> {
    let body = format!(
        "<!doctype html><html lang=\"ja\"><head><meta charset=\"utf-8\"><title>Quaderno4Linux</title></head>\
         <body><p>{message}</p></body></html>"
    );
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    Ok(())
}

fn decode_component(s: &str) -> String {
    let s = s.replace('+', " ");
    urlencoding::decode(&s).map(|c| c.into_owned()).unwrap_or(s)
}

/// Drive API 用のクライアント。
fn http_client() -> Result<Client> {
    // 大きなファイルの転送が途中で打ち切られないよう、全体の時間制限はリクエストごとに付ける。
    Ok(Client::builder()
        .user_agent(concat!("quaderno4linux/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(10))
        .timeout(None)
        .build()?)
}

/// トークンのエンドポイント用のクライアント。`oauth2` のドキュメントに従い、SSRF を防ぐためリダイレ
/// クトをたどらない。
fn token_client() -> Result<Client> {
    Ok(Client::builder()
        .user_agent(concat!("quaderno4linux/", env!("CARGO_PKG_VERSION")))
        .redirect(reqwest::redirect::Policy::none())
        .timeout(API_TIMEOUT)
        .build()?)
}

fn token_error<E: std::error::Error + Send + Sync + 'static>(
    e: RequestTokenError<E, BasicErrorResponse>,
) -> anyhow::Error {
    match e {
        // 連携を解除された、OAuth クライアントを削除したなど。
        RequestTokenError::ServerResponse(r) if *r.error() == BasicErrorResponseType::InvalidGrant => {
            anyhow!("Google アカウントとの連携が無効になりました。連携し直してください ({r})")
        }
        RequestTokenError::ServerResponse(r) => anyhow!("アクセストークンを取得できません: {r}"),
        e => anyhow::Error::new(e).context("アクセストークンを取得できません"),
    }
}

/// Drive API が返すファイルの情報。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DriveFile {
    id: String,
    name: String,
    mime_type: String,
    #[serde(default)]
    size: Option<String>,
    #[serde(default)]
    md5_checksum: Option<String>,
    #[serde(default)]
    modified_time: Option<String>,
}

impl DriveFile {
    fn is_folder(&self) -> bool {
        self.mime_type == FOLDER_MIME
    }

    fn into_entry(self, path: String) -> CloudEntry {
        let is_folder = self.is_folder();
        let revision =
            if is_folder { String::new() } else { self.md5_checksum.or(self.modified_time).unwrap_or_default() };
        CloudEntry { id: self.id, path, is_folder, size: self.size.and_then(|s| s.parse().ok()), revision }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FileList {
    #[serde(default)]
    files: Vec<DriveFile>,
    #[serde(default)]
    next_page_token: Option<String>,
}

/// Google Drive の `folder` (`/Quaderno` など) を同期先にする。
pub struct GoogleDrive {
    http: Client,
    oauth: GoogleClient,
    token_http: Client,
    refresh_token: RefreshToken,
    folder: String,
    keep_revisions: bool,
    access_token: Mutex<Option<(String, Instant)>>,
    /// 相対パスからフォルダ ID への対応。`""` は同期先フォルダ。
    folders: Mutex<HashMap<String, String>>,
}

impl GoogleDrive {
    /// `keep_revisions` なら、アップロードで置き換える前の版を期限なしで残す。
    pub fn new(client: OAuthClient, refresh_token: String, folder: String, keep_revisions: bool) -> Result<Self> {
        Ok(Self {
            http: http_client()?,
            oauth: client.build()?,
            token_http: token_client()?,
            refresh_token: RefreshToken::new(refresh_token),
            folder,
            keep_revisions,
            access_token: Mutex::new(None),
            folders: Mutex::new(HashMap::new()),
        })
    }

    fn access_token(&self) -> Result<String> {
        let mut cached = self.access_token.lock().unwrap();
        if let Some((token, expires)) = cached.as_ref()
            && Instant::now() < *expires
        {
            return Ok(token.clone());
        }
        let token =
            self.oauth.exchange_refresh_token(&self.refresh_token).request(&self.token_http).map_err(token_error)?;
        let access_token = token.access_token().secret().clone();
        // 期限の直前に使って拒否されないよう、少し早めに取り直す。
        let lifetime = token.expires_in().unwrap_or(Duration::from_secs(3600)).saturating_sub(Duration::from_secs(60));
        *cached = Some((access_token.clone(), Instant::now() + lifetime));
        Ok(access_token)
    }

    /// リクエストを送り、アクセストークンが拒否されたら 1 回だけ取り直して送り直す。
    fn send(&self, build: impl Fn(&Client) -> Result<RequestBuilder>) -> Result<Response> {
        let resp = build(&self.http)?.bearer_auth(self.access_token()?).send()?;
        if resp.status().as_u16() != 401 {
            return check(resp);
        }
        *self.access_token.lock().unwrap() = None;
        check(build(&self.http)?.bearer_auth(self.access_token()?).send()?)
    }

    fn children(&self, parent_id: &str) -> Result<Vec<DriveFile>> {
        let q = format!("'{}' in parents and trashed = false", escape_query(parent_id));
        self.files(&q)
    }

    fn files(&self, q: &str) -> Result<Vec<DriveFile>> {
        let fields = format!("nextPageToken,files({FILE_FIELDS})");
        let mut out = Vec::new();
        let mut page_token: Option<String> = None;
        loop {
            let list: FileList = self
                .send(|http| {
                    let mut req = http
                        .get(format!("{API_URL}/files"))
                        .query(&[("q", q), ("fields", &fields), ("pageSize", "1000"), ("spaces", "drive")])
                        .timeout(API_TIMEOUT);
                    if let Some(token) = &page_token {
                        req = req.query(&[("pageToken", token)]);
                    }
                    Ok(req)
                })?
                .json()?;
            out.extend(list.files);
            match list.next_page_token {
                Some(token) => page_token = Some(token),
                None => return Ok(out),
            }
        }
    }

    fn create_folder_in(&self, parent_id: &str, name: &str) -> Result<DriveFile> {
        let body = json!({ "name": name, "mimeType": FOLDER_MIME, "parents": [parent_id] });
        Ok(self
            .send(|http| {
                Ok(http
                    .post(format!("{API_URL}/files"))
                    .query(&[("fields", FILE_FIELDS)])
                    .json(&body)
                    .timeout(API_TIMEOUT))
            })?
            .json()?)
    }

    /// 同期先フォルダの ID。途中のフォルダがなければ作成する。
    fn root_id(&self) -> Result<String> {
        let mut id = "root".to_string();
        for name in self.folder.split('/').filter(|s| !s.is_empty()) {
            let q = format!(
                "'{}' in parents and name = '{}' and mimeType = '{FOLDER_MIME}' and trashed = false",
                escape_query(&id),
                escape_query(name)
            );
            id = match self.files(&q)?.into_iter().next() {
                Some(folder) => folder.id,
                None => self.create_folder_in(&id, name)?.id,
            };
        }
        Ok(id)
    }

    fn folder_id(&self, path: &str) -> Result<String> {
        self.folders
            .lock()
            .unwrap()
            .get(path)
            .cloned()
            .ok_or_else(|| anyhow!("Google Drive にフォルダ {path} が見つかりません"))
    }
}

/// [`GoogleDrive::import`] の結果。
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ImportReport {
    pub imported: usize,
    /// すでに同期先フォルダにあった項目。
    pub already_synced: usize,
    /// PDF 以外の項目 (フォルダを含む)。
    pub not_pdf: usize,
}

impl GoogleDrive {
    /// Picker で選ばれたファイルを同期先フォルダの直下にコピーする。コピーはこのアプリが作ったファイ
    /// ルになるので、以降の同期の対象になる。元のファイルは動かさない。
    pub fn import(&self, file_ids: &[String]) -> Result<ImportReport> {
        let listing = self.list()?;
        let synced: HashSet<&str> = listing.entries.iter().map(|e| e.id.as_str()).collect();
        let mut names: Vec<String> =
            listing.entries.iter().filter(|e| !e.path.contains('/')).map(|e| e.path.clone()).collect();
        let mut report = ImportReport::default();
        for id in file_ids {
            if synced.contains(id.as_str()) {
                report.already_synced += 1;
                continue;
            }
            let file: DriveFile = self
                .send(|http| {
                    Ok(http.get(format!("{API_URL}/files/{id}")).query(&[("fields", FILE_FIELDS)]).timeout(API_TIMEOUT))
                })?
                .json()?;
            if file.is_folder() || !(file.mime_type == "application/pdf" || file.name.to_lowercase().ends_with(".pdf"))
            {
                report.not_pdf += 1;
                continue;
            }
            let name = unique_name(&file.name, &names);
            let body = json!({ "name": name, "parents": [listing.root] });
            self.send(|http| {
                Ok(http
                    .post(format!("{API_URL}/files/{id}/copy"))
                    .query(&[("fields", FILE_FIELDS)])
                    .json(&body)
                    .timeout(API_TIMEOUT))
            })?;
            names.push(name);
            report.imported += 1;
        }
        Ok(report)
    }
}

/// `name` がすでに使われていれば `name (2).pdf`、`name (3).pdf` … を返す (拡張子は保つ)。
fn unique_name(name: &str, existing: &[String]) -> String {
    if !existing.iter().any(|n| n == name) {
        return name.to_string();
    }
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    (2..)
        .map(|n| format!("{stem} ({n}){ext}"))
        .find(|candidate| !existing.iter().any(|e| e == candidate))
        .expect("an unused name exists")
}

impl CloudStorage for GoogleDrive {
    fn list(&self) -> Result<CloudListing> {
        let root = self.root_id()?;
        let mut folders = HashMap::from([(String::new(), root.clone())]);
        let mut seen = HashSet::new();
        let mut entries = Vec::new();
        let mut queue = VecDeque::from([(root.clone(), String::new())]);
        while let Some((id, dir)) = queue.pop_front() {
            for file in self.children(&id)? {
                // Google ドキュメントなどはダウンロードできない。
                if file.mime_type.starts_with("application/vnd.google-apps.") && !file.is_folder() {
                    continue;
                }
                let path = if dir.is_empty() { file.name.clone() } else { format!("{dir}/{}", file.name) };
                // Drive では名前に `/` を使え、同じフォルダに同じ名前の項目を置ける。どちらも端末と対
                // 応させられない。
                if file.name.contains('/') || !seen.insert(path.clone()) {
                    log::warn!("Google Drive の {path} は名前が重複しているか使えない文字を含むため、同期しません");
                    continue;
                }
                if file.is_folder() {
                    folders.insert(path.clone(), file.id.clone());
                    queue.push_back((file.id.clone(), path.clone()));
                }
                entries.push(file.into_entry(path));
            }
        }
        *self.folders.lock().unwrap() = folders;
        Ok(CloudListing { root, entries })
    }

    fn create_folder(&self, path: &str) -> Result<CloudEntry> {
        let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
        let file = self.create_folder_in(&self.folder_id(parent)?, name)?;
        self.folders.lock().unwrap().insert(path.to_string(), file.id.clone());
        Ok(file.into_entry(path.to_string()))
    }

    fn upload(
        &self,
        local: &Path,
        path: &str,
        replace: Option<&CloudEntry>,
        progress: &Progress,
    ) -> Result<CloudEntry> {
        if self.keep_revisions {
            match self.upload_file(local, path, replace, progress, true) {
                Ok(entry) => return Ok(entry),
                // 期限なしで残せる版は 1 ファイルにつき 200 まで。超えたら、版を残さずに保存する。
                Err(e) => {
                    log::warn!("版を残してアップロードできないため、版を残さずにアップロードします ({path}): {e:#}")
                }
            }
        }
        self.upload_file(local, path, replace, progress, false)
    }

    fn download(&self, entry: &CloudEntry, dest: &Path, progress: &Progress) -> Result<()> {
        self.download_file(entry, dest, progress)
    }

    fn move_entry(&self, entry: &CloudEntry, path: &str) -> Result<()> {
        let parent_of = |p: &str| p.rsplit_once('/').map_or("", |(parent, _)| parent).to_string();
        let (old_parent, new_parent) = (self.folder_id(&parent_of(&entry.path))?, self.folder_id(&parent_of(path))?);
        let name = path.rsplit_once('/').map_or(path, |(_, name)| name);
        self.send(|http| {
            let mut req = http.patch(format!("{API_URL}/files/{}", entry.id)).json(&json!({ "name": name }));
            if old_parent != new_parent {
                req = req.query(&[("addParents", &new_parent), ("removeParents", &old_parent)]);
            }
            Ok(req.timeout(API_TIMEOUT))
        })?;
        if entry.is_folder {
            // 中のフォルダの場所も変わる。
            let mut folders = self.folders.lock().unwrap();
            let prefix = format!("{}/", entry.path);
            let moved: Vec<(String, String)> = folders
                .keys()
                .filter_map(|p| {
                    if *p == entry.path {
                        Some((p.clone(), path.to_string()))
                    } else {
                        p.strip_prefix(&prefix).map(|rest| (p.clone(), format!("{path}/{rest}")))
                    }
                })
                .collect();
            for (old, new) in moved {
                let id = folders.remove(&old).expect("listed above");
                folders.insert(new, id);
            }
        }
        Ok(())
    }
}

impl GoogleDrive {
    fn upload_file(
        &self,
        local: &Path,
        path: &str,
        replace: Option<&CloudEntry>,
        progress: &Progress,
        keep_revision: bool,
    ) -> Result<CloudEntry> {
        let total = std::fs::metadata(local)?.len();
        // 大きなファイルも送れるよう、再開可能なアップロードを使う。最初のリクエストでメタデータを送
        // り、返されたセッションの URL に内容を送る。
        let keep = if keep_revision { "true" } else { "false" };
        let params = [("uploadType", "resumable"), ("fields", FILE_FIELDS), ("keepRevisionForever", keep)];
        let session = match replace {
            Some(entry) => self.send(|http| {
                Ok(http
                    .patch(format!("{UPLOAD_URL}/files/{}", entry.id))
                    .query(&params)
                    .json(&json!({}))
                    .timeout(API_TIMEOUT))
            })?,
            None => {
                let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
                let body = json!({ "name": name, "mimeType": "application/pdf", "parents": [self.folder_id(parent)?] });
                self.send(|http| {
                    Ok(http.post(format!("{UPLOAD_URL}/files")).query(&params).json(&body).timeout(API_TIMEOUT))
                })?
            }
        };
        let session = session
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| anyhow!("アップロードを開始できません"))?
            .to_string();
        let file: DriveFile = self
            .send(|http| {
                let reader = ProgressReader { inner: File::open(local)?, done: 0, total, progress: progress.clone() };
                Ok(http
                    .put(&session)
                    .header(reqwest::header::CONTENT_TYPE, "application/pdf")
                    .body(Body::sized(reader, total)))
            })?
            .json()?;
        Ok(file.into_entry(path.to_string()))
    }

    fn download_file(&self, entry: &CloudEntry, dest: &Path, progress: &Progress) -> Result<()> {
        let mut resp =
            self.send(|http| Ok(http.get(format!("{API_URL}/files/{}", entry.id)).query(&[("alt", "media")])))?;
        let total = resp.content_length().or(entry.size).unwrap_or(0);
        let tmp = dest.with_extension("part");
        let mut out = File::create(&tmp)?;
        let mut buf = vec![0u8; 256 * 1024];
        let mut done = 0u64;
        loop {
            let n = resp.read(&mut buf)?;
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n])?;
            done += n as u64;
            progress(done, total);
        }
        out.flush()?;
        drop(out);
        std::fs::rename(&tmp, dest)?;
        Ok(())
    }
}

/// 読み込んだバイト数を進捗コールバックに知らせる。
struct ProgressReader<R> {
    inner: R,
    done: u64,
    total: u64,
    progress: Progress,
}

impl<R: Read> Read for ProgressReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.done += n as u64;
        (self.progress)(self.done, self.total);
        Ok(n)
    }
}

#[derive(Deserialize)]
struct ApiErrorBody {
    error: ApiError,
}

#[derive(Deserialize)]
struct ApiError {
    #[serde(default)]
    message: String,
}

fn check(resp: Response) -> Result<Response> {
    let status = resp.status();
    if status.is_success() {
        return Ok(resp);
    }
    let text = resp.text().unwrap_or_default();
    let message = serde_json::from_str::<ApiErrorBody>(&text).map(|b| b.error.message).unwrap_or(text);
    Err(anyhow!("Google Drive API のエラー ({status}): {message}"))
}

/// Drive の検索クエリの文字列リテラルの中で使えるようにする。
fn escape_query(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\'', "\\'")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_query_literals() {
        assert_eq!(escape_query(r"it's a\b"), r"it\'s a\\b");
    }

    #[test]
    fn unique_names() {
        let existing = vec!["a.pdf".to_string(), "a (2).pdf".to_string()];
        assert_eq!(unique_name("b.pdf", &existing), "b.pdf");
        assert_eq!(unique_name("a.pdf", &existing), "a (3).pdf");
    }

    #[test]
    fn picker_parameters_are_added_only_when_picking() {
        let client = OAuthClient { client_id: "id".into(), client_secret: "s".into() };
        let plain = Authorization::start(client.clone(), false).unwrap();
        assert!(!plain.url().contains("trigger_onepick"));
        let pick = Authorization::start(client, true).unwrap();
        assert!(pick.url().contains("trigger_onepick=true"));
        assert!(pick.url().contains("mimetypes=application%2Fpdf"));
    }

    #[test]
    fn authorization_url_uses_pkce_and_loopback() {
        let auth = Authorization::start(OAuthClient { client_id: "id.apps".into(), client_secret: "s".into() }, false)
            .unwrap();
        let url = auth.url();
        assert!(url.starts_with(AUTH_URL));
        assert!(url.contains("client_id=id.apps"));
        assert!(url.contains("code_challenge_method=S256"));
        assert!(url.contains("access_type=offline"));
        assert!(url.contains("redirect_uri=http%3A%2F%2F127.0.0.1%3A"));
    }

    #[test]
    fn receives_the_authorization_code() {
        let auth = Authorization::start(OAuthClient::default(), true).unwrap();
        let addr = auth.listener.local_addr().unwrap();
        let state = auth.state.secret().clone();
        let browser = std::thread::spawn(move || {
            for target in
                ["/favicon.ico".to_string(), format!("/?picked_file_ids=f1%2Cf2&code=4%2Fabc&scope=x&state={state}")]
            {
                let mut s = TcpStream::connect(addr).unwrap();
                write!(s, "GET {target} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").unwrap();
                let mut reply = String::new();
                s.read_to_string(&mut reply).unwrap();
            }
        });
        auth.listener.set_nonblocking(false).unwrap();
        let (first, _) = auth.listener.accept().unwrap();
        assert_eq!(receive_redirect(first, auth.state.secret()).unwrap(), None);
        let (second, _) = auth.listener.accept().unwrap();
        let redirect = receive_redirect(second, auth.state.secret()).unwrap().unwrap();
        assert_eq!(redirect, Redirect { code: "4/abc".into(), picked_file_ids: vec!["f1".into(), "f2".into()] });
        browser.join().unwrap();
    }
}
