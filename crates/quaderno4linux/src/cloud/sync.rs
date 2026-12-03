//! 端末とクラウドストレージの同期。クラウドを端末の保管庫として使う。
//!
//! 前回の同期のあと両方にあった項目を [`SyncState`] に記録しておき、今回の一覧と比べて、どちらで追
//! 加、変更されたかを判断する。
//!
//! * 片方だけで追加または変更されたファイルは、もう片方に反映する。
//! * 両方で変更されたファイルは両方の版を残す。クラウドの版は `名前 (クラウド).pdf` として両方に保
//!   存し、元の名前のファイルは端末の版にする。
//! * 削除はどちらにも反映しない。端末で削除した項目はクラウドに残り (バックアップ)、クラウドで削除し
//!   た項目は端末に残る。削除された側に自動で戻すこともしない。端末に戻すときは、利用者が選んで
//!   [`SyncState::restore`] する。
//! * 端末で名前を変えたり移動したりした項目は、端末の文書 ID で追いかけ、クラウドでも名前の変更や移
//!   動として反映する (古い名前のまま重複して残らないようにする)。
//! * 利用者が同期しないことにした項目 ([`SyncState::excluded`]) とその中身は、どちらにも反映しない。
//! * 端末で扱えるのは PDF だけなので、クラウドの PDF 以外のファイルは無視する。

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use anyhow::{Result, anyhow};
use quaderno_core::{DeviceClient, Entry, EntryType, Progress, ROOT_FOLDER_ID, format_utc};

use super::storage::{CloudEntry, CloudStorage};

/// 前回の同期のあと、端末とクラウドの両方にあった項目と、そのときの版。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncedItem {
    pub is_folder: bool,
    pub device: String,
    pub cloud: String,
    /// 端末の文書 (フォルダ) ID。名前の変更や移動を見つけるのに使う。
    #[serde(default)]
    pub device_id: Option<String>,
}

/// 前回の同期の状態。端末と同期先の組み合わせごとに保存する。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncState {
    /// 同期先フォルダを識別する値 ([`super::storage::CloudListing::root`])。
    #[serde(default)]
    pub root: String,
    /// 最後にすべての項目を同期できた日時 (UTC の ISO 8601)。
    #[serde(default)]
    pub last_synced: Option<String>,
    /// 相対パスごとの、前回の同期のあと両方にあった項目。片方で削除されたまま残した項目も含む。
    #[serde(default)]
    pub synced: BTreeMap<String, SyncedItem>,
    /// 前回の同期のあとクラウドにあった項目 (相対パスと、フォルダかどうか)。ファイル一覧に表示する。
    #[serde(default)]
    pub cloud: BTreeMap<String, bool>,
    /// 同期しない項目の相対パス。フォルダならその中身も同期しない。新しい項目は同期する。
    #[serde(default)]
    pub excluded: BTreeSet<String>,
}

impl SyncState {
    /// `path` から読み込む。ファイルがなければ空の状態を返す。
    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read(path) {
            Ok(data) => Ok(serde_json::from_slice(&data)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }

    /// `path` か、それを含むフォルダが同期しない項目なら `true`。
    pub fn is_excluded(&self, path: &str) -> bool {
        is_excluded(&self.excluded, path)
    }

    /// クラウドにあり、端末から削除した項目 (同期したあと端末で削除した項目) なら `true`。
    pub fn deleted_on_device(&self, path: &str) -> bool {
        self.cloud.contains_key(path) && self.synced.contains_key(path)
    }

    /// 端末から削除した項目 `path` (フォルダならその中身も) を、次の同期で端末に戻すようにする。前回の
    /// 同期の記録を消すと、クラウドにだけある新しい項目として端末にダウンロードされる。
    pub fn restore(&mut self, path: &str) {
        self.synced.retain(|p, _| !is_within(p, path));
        self.excluded.retain(|e| !is_within(e, path) && !is_within(path, e));
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        // 書き込みの途中で終了しても前の状態が壊れないよう、別のファイルに書いてから置き換える。
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(tmp, path)?;
        Ok(())
    }
}

/// 同期の結果。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SyncReport {
    pub uploaded: usize,
    pub downloaded: usize,
    /// クラウドでも名前を変えたり移動したりした項目。
    pub moved: usize,
    pub conflicts: usize,
    /// 同期しなかった項目 (片方ではフォルダ、もう片方ではファイルになっているなど)。
    pub skipped: Vec<String>,
}

/// 端末の項目の、ルートフォルダ (`Document`) からの相対パス。
pub fn device_path(entry: &Entry) -> Option<&str> {
    entry.entry_path.split_once('/').map(|(_, rest)| rest)
}

/// `path` が `folder` そのものか、その中にあれば `true`。
fn is_within(path: &str, folder: &str) -> bool {
    path == folder || path.strip_prefix(folder).is_some_and(|rest| rest.starts_with('/'))
}

fn is_excluded(excluded: &BTreeSet<String>, path: &str) -> bool {
    excluded.iter().any(|e| is_within(path, e))
}

/// `path` が `from` の中にあれば、`from` を `to` に置き換えたパスを返す。
fn moved_path(path: &str, from: &str, to: &str) -> Option<String> {
    if path == from {
        Some(to.to_string())
    } else {
        path.strip_prefix(from).filter(|rest| rest.starts_with('/')).map(|rest| format!("{to}{rest}"))
    }
}

/// `map` のキーのうち `from` の中にあるものを `to` の中に移す。
fn move_keys<V>(map: &mut BTreeMap<String, V>, from: &str, to: &str) {
    let keys: Vec<String> = map.keys().filter(|k| is_within(k, from)).cloned().collect();
    for key in keys {
        let value = map.remove(&key).expect("the key exists");
        map.insert(moved_path(&key, from, to).expect("the key is within `from`"), value);
    }
}

/// 端末とクラウドを同期する。`state` は前回の同期の状態で、同期のあとの状態に更新する。途中で失敗
/// しても、それまでに同期できた項目は `state` に反映する。
pub fn sync(
    device: &DeviceClient,
    cloud: &dyn CloudStorage,
    state: &mut SyncState,
    detail: &dyn Fn(String),
    progress: &Progress,
) -> Result<SyncReport> {
    detail("端末とクラウドの一覧を取得しています".into());
    let mut dev = DeviceSide::load(device)?;
    let listing = cloud.list()?;
    if listing.root != state.root {
        // 同期先が変わった (Drive のフォルダを作り直した、別のアカウントにしたなど)。前回の状態は使
        // えない。
        state.synced.clear();
        state.root = listing.root.clone();
    }
    let mut cl = CloudSide::new(listing.entries);
    let included = |nodes: BTreeMap<String, Node>| -> BTreeMap<String, Node> {
        nodes.into_iter().filter(|(p, _)| !state.is_excluded(p)).collect()
    };
    let plan = plan(&included(dev.nodes()), &included(cl.nodes()), &state.synced);

    let work = WorkDir::new()?;
    let mut report = SyncReport { skipped: plan.skipped, ..Default::default() };
    let mut failed = BTreeSet::new();
    let mut result = Ok(());
    for (i, action) in plan.actions.iter().enumerate() {
        detail(action.describe());
        let mut ctx = Apply { device, cloud, dev: &mut dev, cl: &mut cl, work: &work, progress };
        if let Err(e) = ctx.apply(action, &mut report) {
            failed.extend(plan.actions[i..].iter().flat_map(|a| a.paths()).map(str::to_owned));
            result = Err(e);
            break;
        }
    }

    detail("同期の状態を保存しています".into());
    let settled = DeviceSide::load(device).and_then(|dev| Ok((dev, cloud.list()?)));
    match settled {
        Ok((dev, listing)) => settle(state, &dev.nodes(), &CloudSide::new(listing.entries).nodes(), &failed),
        Err(e) if result.is_ok() => return Err(e),
        // 同期のエラーのほうを報告する。状態は更新しないので、次の同期で確かめ直す。
        Err(_) => {}
    }
    result?;
    state.last_synced = Some(format_utc(SystemTime::now()));
    Ok(report)
}

/// 同期の判断に使う、片方の項目。
#[derive(Clone, Debug)]
struct Node {
    is_folder: bool,
    revision: String,
    size: Option<u64>,
    /// 端末の文書 (フォルダ) ID。クラウドの項目では `None`。
    device_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Action {
    CreateCloudFolder(String),
    CreateDeviceFolder(String),
    /// 端末で名前を変えたり移動したりした項目を、クラウドでも同じようにする。
    MoveOnCloud {
        from: String,
        to: String,
    },
    Upload {
        path: String,
        replace: bool,
    },
    Download {
        path: String,
        replace: bool,
    },
    Conflict(String),
}

impl Action {
    /// 操作の対象のパス。
    fn paths(&self) -> Vec<&str> {
        match self {
            Action::CreateCloudFolder(p)
            | Action::CreateDeviceFolder(p)
            | Action::Upload { path: p, .. }
            | Action::Download { path: p, .. }
            | Action::Conflict(p) => vec![p],
            Action::MoveOnCloud { from, to } => vec![from, to],
        }
    }

    /// 操作のあとに項目がある場所。
    fn target(&self) -> &str {
        match self {
            Action::CreateCloudFolder(p)
            | Action::CreateDeviceFolder(p)
            | Action::Upload { path: p, .. }
            | Action::Download { path: p, .. }
            | Action::Conflict(p)
            | Action::MoveOnCloud { to: p, .. } => p,
        }
    }

    fn describe(&self) -> String {
        match self {
            Action::CreateCloudFolder(p) => format!("クラウドにフォルダを作成しています: {p}"),
            Action::CreateDeviceFolder(p) => format!("端末にフォルダを作成しています: {p}"),
            Action::MoveOnCloud { from, to } => format!("クラウドで名前を変更しています: {from} → {to}"),
            Action::Upload { path, .. } => format!("アップロードしています: {path}"),
            Action::Download { path, .. } => format!("ダウンロードしています: {path}"),
            Action::Conflict(p) => format!("両方で変更されたファイルを保存しています: {p}"),
        }
    }
}

struct Plan {
    actions: Vec<Action>,
    skipped: Vec<String>,
}

/// 前回の同期の状態 `synced` と今の一覧を比べて、行う操作を決める。操作の順番は、フォルダの作成と
/// 名前の変更・移動 (行き先の浅い順)、ファイルの転送。
fn plan(
    device: &BTreeMap<String, Node>,
    cloud: &BTreeMap<String, Node>,
    synced: &BTreeMap<String, SyncedItem>,
) -> Plan {
    // 端末で名前を変えたり移動したりした項目を見つけ、クラウドの一覧と前回の状態をその行き先に移して
    // から比べる。フォルダを移したときは中身も一緒に移るので、浅い項目から見る。
    let mut cloud = cloud.clone();
    let mut synced = synced.clone();
    let mut moves = Vec::new();
    let device_paths: HashMap<&str, &str> =
        device.iter().filter_map(|(p, n)| Some((n.device_id.as_deref()?, p.as_str()))).collect();
    let old_paths: Vec<String> = synced.keys().cloned().collect();
    for old in old_paths {
        let Some(item) = synced.get(&old) else { continue };
        let Some(&new) = item.device_id.as_deref().and_then(|id| device_paths.get(id)) else { continue };
        let movable = new != old
            && !device.contains_key(&old)
            && cloud.get(&old).is_some_and(|c| c.is_folder == item.is_folder)
            && !cloud.contains_key(new)
            && !synced.contains_key(new);
        if movable {
            move_keys(&mut cloud, &old, new);
            move_keys(&mut synced, &old, new);
            moves.push(Action::MoveOnCloud { from: old, to: new.to_string() });
        }
    }

    let paths: BTreeSet<&str> = device.keys().chain(cloud.keys()).map(String::as_str).collect();
    let mut creates = Vec::new();
    let mut transfers = Vec::new();
    let mut skipped = Vec::new();

    for &p in &paths {
        let (d, c) = (device.get(p), cloud.get(p));
        if let (Some(d), Some(c)) = (d, c)
            && d.is_folder != c.is_folder
        {
            skipped.push(p.to_string());
            continue;
        }
        if d.or(c).is_some_and(|n| n.is_folder) {
            continue;
        }
        let s = synced.get(p).filter(|s| !s.is_folder);
        let path = p.to_string();
        match (d, c, s) {
            (Some(d), Some(c), None) => {
                // 初めて同期する。大きさが同じなら同じファイルとみなす。
                if d.size != c.size {
                    transfers.push(Action::Conflict(path));
                }
            }
            (Some(d), Some(c), Some(s)) => match (d.revision != s.device, c.revision != s.cloud) {
                (false, false) => {}
                (true, false) => transfers.push(Action::Upload { path, replace: true }),
                (false, true) => transfers.push(Action::Download { path, replace: true }),
                (true, true) => transfers.push(Action::Conflict(path)),
            },
            // 前回の同期のあと片方で削除された。もう片方に残すだけにする。
            (Some(_), None, Some(_)) | (None, Some(_), Some(_)) => {}
            (Some(_), None, None) => transfers.push(Action::Upload { path, replace: false }),
            (None, Some(_), None) => transfers.push(Action::Download { path, replace: false }),
            (None, None, _) => {}
        }
    }

    // 片方で削除されたフォルダは、中に新しく入れる項目があるときだけ作り直す。中の項目を先に決める
    // ため、深い順に見る。
    for &p in paths.iter().rev() {
        let (d, c) = (device.get(p), cloud.get(p));
        let was_synced = synced.get(p).is_some_and(|s| s.is_folder);
        let needed = || {
            let prefix = format!("{p}/");
            transfers.iter().chain(&creates).any(|a: &Action| a.target().starts_with(&prefix))
        };
        match (d, c) {
            (Some(d), None) if d.is_folder && (!was_synced || needed()) => {
                creates.push(Action::CreateCloudFolder(p.to_string()))
            }
            (None, Some(c)) if c.is_folder && (!was_synced || needed()) => {
                creates.push(Action::CreateDeviceFolder(p.to_string()))
            }
            _ => {}
        }
    }

    // 行き先の親フォルダが先にできているよう、フォルダの作成と移動を行き先の浅い順に並べる。
    let mut structure: Vec<Action> = moves.into_iter().chain(creates).collect();
    structure.sort_by(|a, b| a.target().cmp(b.target()));
    let actions = structure.into_iter().chain(transfers).collect();
    Plan { actions, skipped }
}

/// 同期のあとの一覧から、次の同期で使う状態を作る。同期できていない項目 (`failed`) と同期しない項
/// 目は、前回の状態のままにする。片方で削除されたまま残した項目も、前回の状態を残す。残さないと、次
/// の同期で新しい項目とみなして、削除された側に戻してしまう。
fn settle(
    state: &mut SyncState,
    device: &BTreeMap<String, Node>,
    cloud: &BTreeMap<String, Node>,
    failed: &BTreeSet<String>,
) {
    let old = std::mem::take(&mut state.synced);
    let paths: BTreeSet<&String> = device.keys().chain(cloud.keys()).chain(old.keys()).collect();
    for p in paths {
        let keep_old = || old.get(p).map(|s| (p.clone(), s.clone()));
        if failed.contains(p) || is_excluded(&state.excluded, p) {
            state.synced.extend(keep_old());
            continue;
        }
        match (device.get(p), cloud.get(p)) {
            (Some(d), Some(c)) if d.is_folder == c.is_folder => {
                let item = SyncedItem {
                    is_folder: d.is_folder,
                    device: d.revision.clone(),
                    cloud: c.revision.clone(),
                    device_id: d.device_id.clone(),
                };
                state.synced.insert(p.clone(), item);
            }
            (Some(_), None) | (None, Some(_)) => state.synced.extend(keep_old()),
            _ => {}
        }
    }
    state.cloud = cloud.iter().map(|(p, n)| (p.clone(), n.is_folder)).collect();
}

/// 端末の項目。相対パスごとに持つ。
struct DeviceSide {
    entries: BTreeMap<String, Entry>,
}

impl DeviceSide {
    fn load(client: &DeviceClient) -> Result<Self> {
        let entries = client
            .walk(ROOT_FOLDER_ID)?
            .into_iter()
            .filter(|e| e.entry_type != EntryType::Unknown)
            .filter_map(|e| Some((device_path(&e)?.to_string(), e)))
            .collect();
        Ok(Self { entries })
    }

    fn nodes(&self) -> BTreeMap<String, Node> {
        self.entries
            .iter()
            .map(|(p, e)| {
                let revision = if e.is_folder() {
                    String::new()
                } else {
                    // 端末は内容のハッシュを返さないので、更新日時と大きさで変更を見分ける。
                    let date = e.modified_date.as_deref().or(e.created_date.as_deref()).unwrap_or_default();
                    format!("{date}|{}", e.file_size.unwrap_or(0))
                };
                let node =
                    Node { is_folder: e.is_folder(), revision, size: e.file_size, device_id: Some(e.entry_id.clone()) };
                (p.clone(), node)
            })
            .collect()
    }

    fn get(&self, path: &str) -> Result<&Entry> {
        self.entries.get(path).ok_or_else(|| anyhow!("端末に {path} が見つかりません"))
    }

    fn folder_id(&self, path: &str) -> Result<String> {
        if path.is_empty() {
            return Ok(ROOT_FOLDER_ID.into());
        }
        Ok(self.get(path)?.entry_id.clone())
    }
}

/// クラウドの項目。相対パスごとに持つ。
struct CloudSide {
    entries: BTreeMap<String, CloudEntry>,
}

impl CloudSide {
    fn new(entries: Vec<CloudEntry>) -> Self {
        let entries = entries
            .into_iter()
            .filter(|e| e.is_folder || e.name().to_lowercase().ends_with(".pdf"))
            .map(|e| (e.path.clone(), e))
            .collect();
        Self { entries }
    }

    fn nodes(&self) -> BTreeMap<String, Node> {
        self.entries
            .iter()
            .map(|(p, e)| {
                (
                    p.clone(),
                    Node { is_folder: e.is_folder, revision: e.revision.clone(), size: e.size, device_id: None },
                )
            })
            .collect()
    }

    fn get(&self, path: &str) -> Result<&CloudEntry> {
        self.entries.get(path).ok_or_else(|| anyhow!("クラウドに {path} が見つかりません"))
    }
}

/// 転送のための一時ディレクトリ。端末へのアップロードはファイル名を文書名に使うので、ファイルごと
/// にサブディレクトリを分け、その中に目的の名前で置く。
struct WorkDir {
    dir: PathBuf,
    next: Cell<usize>,
}

impl WorkDir {
    fn new() -> Result<Self> {
        let dir = std::env::temp_dir().join(format!("quaderno4linux-sync-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir)?;
        Ok(Self { dir, next: Cell::new(0) })
    }

    fn file(&self, name: &str) -> Result<PathBuf> {
        let n = self.next.replace(self.next.get() + 1);
        let dir = self.dir.join(n.to_string());
        std::fs::create_dir_all(&dir)?;
        Ok(dir.join(name))
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

struct Apply<'a> {
    device: &'a DeviceClient,
    cloud: &'a dyn CloudStorage,
    dev: &'a mut DeviceSide,
    cl: &'a mut CloudSide,
    work: &'a WorkDir,
    progress: &'a Progress,
}

impl Apply<'_> {
    fn apply(&mut self, action: &Action, report: &mut SyncReport) -> Result<()> {
        match action {
            Action::CreateCloudFolder(path) => {
                let entry = self.cloud.create_folder(path)?;
                self.cl.entries.insert(path.clone(), entry);
            }
            Action::CreateDeviceFolder(path) => {
                let (parent, name) = split_path(path);
                self.device.create_folder(&self.dev.folder_id(parent)?, name)?;
                // 中にファイルを入れるのに、作成したフォルダの項目が要る。
                let entry = self.device.resolve_path(&format!("Document/{path}"))?;
                self.dev.entries.insert(path.clone(), entry);
            }
            Action::Upload { path, replace } => {
                let local = self.fetch_from_device(path, split_path(path).1)?;
                let replace = if *replace { Some(self.cl.get(path)?.clone()) } else { None };
                let entry = self.cloud.upload(&local, path, replace.as_ref(), self.progress)?;
                self.cl.entries.insert(path.clone(), entry);
                report.uploaded += 1;
            }
            Action::Download { path, replace } => {
                let local = self.fetch_from_cloud(path, split_path(path).1)?;
                if *replace {
                    // 端末の文書は内容だけを置き換えられないので、削除してからアップロードする。失敗
                    // しても、クラウドの版から次の同期で戻せる。
                    self.device.delete(self.dev.get(path)?)?;
                    self.dev.entries.remove(path);
                }
                self.to_device(&local, split_path(path).0)?;
                report.downloaded += 1;
            }
            Action::Conflict(path) => {
                let (parent, name) = split_path(path);
                let copy_name = self.conflict_name(parent, name);
                let copy_path = join_path(parent, &copy_name);
                let cloud_version = self.fetch_from_cloud(path, &copy_name)?;
                self.to_device(&cloud_version, parent)?;
                self.cloud.upload(&cloud_version, &copy_path, None, self.progress)?;
                let device_version = self.fetch_from_device(path, name)?;
                let replace = self.cl.get(path)?.clone();
                self.cloud.upload(&device_version, path, Some(&replace), self.progress)?;
                report.conflicts += 1;
            }
            Action::MoveOnCloud { from, to } => {
                let entry = self.cl.get(from)?.clone();
                self.cloud.move_entry(&entry, to)?;
                // フォルダなら中身の場所も変わる。
                let moved: Vec<CloudEntry> = self
                    .cl
                    .entries
                    .values()
                    .filter(|e| is_within(&e.path, from))
                    .map(|e| CloudEntry { path: moved_path(&e.path, from, to).expect("within `from`"), ..e.clone() })
                    .collect();
                self.cl.entries.retain(|p, _| !is_within(p, from));
                self.cl.entries.extend(moved.into_iter().map(|e| (e.path.clone(), e)));
                report.moved += 1;
            }
        }
        Ok(())
    }

    /// 端末の文書を一時ディレクトリに `name` でダウンロードする。
    fn fetch_from_device(&self, path: &str, name: &str) -> Result<PathBuf> {
        let local = self.work.file(name)?;
        self.device.download_document(&self.dev.get(path)?.entry_id, &local, self.progress)?;
        Ok(local)
    }

    /// クラウドのファイルを一時ディレクトリに `name` でダウンロードする。
    fn fetch_from_cloud(&self, path: &str, name: &str) -> Result<PathBuf> {
        let local = self.work.file(name)?;
        self.cloud.download(self.cl.get(path)?, &local, self.progress)?;
        Ok(local)
    }

    fn to_device(&self, local: &Path, parent: &str) -> Result<()> {
        self.device.upload_file(local, &self.dev.folder_id(parent)?, self.progress)?;
        Ok(())
    }

    /// 両方で変更されたファイルのクラウドの版に付ける、どちらでも使われていない名前。
    fn conflict_name(&self, parent: &str, name: &str) -> String {
        let (stem, ext) = match name.rfind('.') {
            Some(i) if i > 0 => (&name[..i], &name[i..]),
            _ => (name, ""),
        };
        (1..)
            .map(|n| if n == 1 { format!("{stem} (クラウド){ext}") } else { format!("{stem} (クラウド {n}){ext}") })
            .find(|candidate| {
                let p = join_path(parent, candidate);
                !self.dev.entries.contains_key(&p) && !self.cl.entries.contains_key(&p)
            })
            .expect("an unused name exists")
    }
}

/// `a/b/c.pdf` を `("a/b", "c.pdf")` に分ける。
fn split_path(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

fn join_path(parent: &str, name: &str) -> String {
    if parent.is_empty() { name.to_string() } else { format!("{parent}/{name}") }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(rev: &str, size: u64) -> Node {
        Node { is_folder: false, revision: rev.into(), size: Some(size), device_id: None }
    }

    fn folder() -> Node {
        Node { is_folder: true, revision: String::new(), size: None, device_id: None }
    }

    /// 端末の項目 (文書 ID 付き)。
    fn on_device(node: Node, id: &str) -> Node {
        Node { device_id: Some(id.into()), ..node }
    }

    fn nodes(items: &[(&str, Node)]) -> BTreeMap<String, Node> {
        items.iter().map(|(p, n)| (p.to_string(), n.clone())).collect()
    }

    fn synced(items: &[(&str, bool, &str, &str)]) -> BTreeMap<String, SyncedItem> {
        items
            .iter()
            .map(|(p, f, d, c)| {
                let item = SyncedItem { is_folder: *f, device: d.to_string(), cloud: c.to_string(), device_id: None };
                (p.to_string(), item)
            })
            .collect()
    }

    /// 文書 ID 付きの前回の同期の記録。
    fn synced_with_ids(items: &[(&str, bool, &str)]) -> BTreeMap<String, SyncedItem> {
        items
            .iter()
            .map(|(p, f, id)| {
                let (device, cloud) = if *f { ("", "") } else { ("d", "c") };
                let item = SyncedItem {
                    is_folder: *f,
                    device: device.into(),
                    cloud: cloud.into(),
                    device_id: Some(id.to_string()),
                };
                (p.to_string(), item)
            })
            .collect()
    }

    fn upload(p: &str, replace: bool) -> Action {
        Action::Upload { path: p.into(), replace }
    }

    fn download(p: &str, replace: bool) -> Action {
        Action::Download { path: p.into(), replace }
    }

    fn moved(from: &str, to: &str) -> Action {
        Action::MoveOnCloud { from: from.into(), to: to.into() }
    }

    #[test]
    fn first_sync_copies_both_ways() {
        let device = nodes(&[("A", folder()), ("A/x.pdf", file("d1", 1)), ("same.pdf", file("d2", 5))]);
        let cloud = nodes(&[("B", folder()), ("B/y.pdf", file("c1", 2)), ("same.pdf", file("c2", 5))]);
        let plan = plan(&device, &cloud, &BTreeMap::new());
        assert_eq!(
            plan.actions,
            vec![
                Action::CreateCloudFolder("A".into()),
                Action::CreateDeviceFolder("B".into()),
                upload("A/x.pdf", false),
                download("B/y.pdf", false),
            ]
        );
    }

    #[test]
    fn first_sync_keeps_both_versions_when_sizes_differ() {
        let device = nodes(&[("a.pdf", file("d", 1))]);
        let cloud = nodes(&[("a.pdf", file("c", 2))]);
        assert_eq!(plan(&device, &cloud, &BTreeMap::new()).actions, vec![Action::Conflict("a.pdf".into())]);
    }

    #[test]
    fn changes_go_to_the_other_side() {
        let device = nodes(&[("dev.pdf", file("d2", 1)), ("cloud.pdf", file("d", 1)), ("both.pdf", file("d2", 1))]);
        let cloud = nodes(&[("dev.pdf", file("c", 1)), ("cloud.pdf", file("c2", 1)), ("both.pdf", file("c2", 1))]);
        let state =
            synced(&[("dev.pdf", false, "d", "c"), ("cloud.pdf", false, "d", "c"), ("both.pdf", false, "d", "c")]);
        assert_eq!(
            plan(&device, &cloud, &state).actions,
            vec![Action::Conflict("both.pdf".into()), download("cloud.pdf", true), upload("dev.pdf", true)]
        );
    }

    #[test]
    fn deletions_stay_on_one_side() {
        let device = nodes(&[("gone-on-cloud.pdf", file("d", 1)), ("edited.pdf", file("d2", 1))]);
        let cloud = nodes(&[("gone-on-device.pdf", file("c2", 1))]);
        let state = synced(&[
            ("gone-on-cloud.pdf", false, "d", "c"),
            ("gone-on-device.pdf", false, "d", "c"),
            ("edited.pdf", false, "d", "c"),
        ]);
        assert!(plan(&device, &cloud, &state).actions.is_empty());
    }

    #[test]
    fn deleted_folder_is_recreated_only_for_new_files() {
        let device = nodes(&[]);
        let cloud = nodes(&[
            ("A", folder()),
            ("A/old.pdf", file("c", 1)),
            ("A/B", folder()),
            ("A/B/new.pdf", file("c", 1)),
            ("C", folder()),
            ("C/old.pdf", file("c", 1)),
        ]);
        let state = synced(&[
            ("A", true, "", ""),
            ("A/old.pdf", false, "d", "c"),
            ("A/B", true, "", ""),
            ("C", true, "", ""),
            ("C/old.pdf", false, "d", "c"),
        ]);
        assert_eq!(
            plan(&device, &cloud, &state).actions,
            vec![
                Action::CreateDeviceFolder("A".into()),
                Action::CreateDeviceFolder("A/B".into()),
                download("A/B/new.pdf", false),
            ]
        );
    }

    #[test]
    fn renamed_file_is_renamed_on_cloud() {
        let device = nodes(&[("new.pdf", on_device(file("d2", 1), "doc1"))]);
        let cloud = nodes(&[("old.pdf", file("c", 1))]);
        let state = synced_with_ids(&[("old.pdf", false, "doc1")]);
        // 名前を変えたあとの内容も比べる (端末で名前の変更と同時に書き込みもされた)。
        assert_eq!(plan(&device, &cloud, &state).actions, vec![moved("old.pdf", "new.pdf"), upload("new.pdf", true)]);
    }

    #[test]
    fn renamed_folder_is_moved_with_its_contents() {
        let device = nodes(&[
            ("B", on_device(folder(), "f1")),
            ("B/x.pdf", on_device(file("d", 1), "doc1")),
            ("B/sub", on_device(folder(), "f2")),
            ("B/sub/new.pdf", on_device(file("d", 1), "doc2")),
        ]);
        let cloud = nodes(&[("A", folder()), ("A/x.pdf", file("c", 1)), ("A/sub", folder())]);
        let state = synced_with_ids(&[("A", true, "f1"), ("A/x.pdf", false, "doc1"), ("A/sub", true, "f2")]);
        assert_eq!(plan(&device, &cloud, &state).actions, vec![moved("A", "B"), upload("B/sub/new.pdf", false)]);
    }

    #[test]
    fn moving_into_a_new_folder_creates_it_first() {
        let device = nodes(&[("New", on_device(folder(), "f9")), ("New/x.pdf", on_device(file("d", 1), "doc1"))]);
        let cloud = nodes(&[("x.pdf", file("c", 1))]);
        let state = synced_with_ids(&[("x.pdf", false, "doc1")]);
        assert_eq!(
            plan(&device, &cloud, &state).actions,
            vec![Action::CreateCloudFolder("New".into()), moved("x.pdf", "New/x.pdf")]
        );
    }

    #[test]
    fn excluded_paths_include_their_contents() {
        let excluded = ["A".to_string()].into();
        assert!(is_excluded(&excluded, "A"));
        assert!(is_excluded(&excluded, "A/x.pdf"));
        assert!(!is_excluded(&excluded, "A (2)"));
        assert!(!is_excluded(&excluded, "AB/x.pdf"));
    }

    #[test]
    fn restore_forgets_the_deleted_items() {
        let mut state = SyncState {
            synced: synced(&[("A", true, "", ""), ("A/x.pdf", false, "d", "c"), ("B.pdf", false, "d", "c")]),
            cloud: [("A".to_string(), true), ("A/x.pdf".to_string(), false), ("B.pdf".to_string(), false)].into(),
            excluded: ["A/x.pdf".to_string()].into(),
            ..Default::default()
        };
        assert!(state.deleted_on_device("A/x.pdf"));
        state.restore("A");
        assert!(!state.deleted_on_device("A/x.pdf"));
        assert!(state.excluded.is_empty());
        assert_eq!(state.synced.keys().collect::<Vec<_>>(), ["B.pdf"]);
    }

    #[test]
    fn mismatched_types_are_skipped() {
        let device = nodes(&[("x.pdf", folder())]);
        let cloud = nodes(&[("x.pdf", file("c", 1))]);
        let plan = plan(&device, &cloud, &BTreeMap::new());
        assert!(plan.actions.is_empty());
        assert_eq!(plan.skipped, vec!["x.pdf".to_string()]);
    }

    #[test]
    fn settle_keeps_failed_items() {
        let mut state = SyncState { synced: synced(&[("failed.pdf", false, "d", "c")]), ..Default::default() };
        let device = nodes(&[("failed.pdf", file("d2", 1)), ("ok.pdf", file("d", 1)), ("only.pdf", file("d", 1))]);
        let cloud = nodes(&[("failed.pdf", file("c", 1)), ("ok.pdf", file("c", 1))]);
        settle(&mut state, &device, &cloud, &["failed.pdf".to_string()].into());
        assert_eq!(state.synced, synced(&[("failed.pdf", false, "d", "c"), ("ok.pdf", false, "d", "c")]));
        assert_eq!(state.cloud.keys().collect::<Vec<_>>(), ["failed.pdf", "ok.pdf"]);
    }

    #[test]
    fn settle_keeps_items_left_on_one_side_and_excluded_items() {
        let mut state = SyncState {
            synced: synced(&[("gone.pdf", false, "d", "c"), ("X/a.pdf", false, "d", "c")]),
            excluded: ["X".to_string()].into(),
            ..Default::default()
        };
        let device = nodes(&[("gone.pdf", file("d", 1)), ("X", folder()), ("X/a.pdf", file("d2", 1))]);
        let cloud = nodes(&[("X", folder()), ("X/a.pdf", file("c", 1))]);
        settle(&mut state, &device, &cloud, &BTreeSet::new());
        assert_eq!(state.synced, synced(&[("gone.pdf", false, "d", "c"), ("X/a.pdf", false, "d", "c")]));
        assert_eq!(state.cloud.keys().collect::<Vec<_>>(), ["X", "X/a.pdf"]);
    }
}
