//! 端末とクラウドストレージの双方向同期。
//!
//! 前回の同期のあと両方にあった項目を [`SyncState`] に記録しておき、今回の一覧と比べて、どちらで追
//! 加、変更、削除されたかを判断する。
//!
//! * 片方だけで追加または変更されたファイルは、もう片方に反映する。
//! * 両方で変更されたファイルは両方の版を残す。クラウドの版は `名前 (クラウド).pdf` として両方に保
//!   存し、元の名前のファイルは端末の版にする。
//! * 片方で削除された項目は、もう片方でも削除する。ただし、もう片方で変更されていれば削除せずに戻す。
//! * 端末で扱えるのは PDF だけなので、クラウドの PDF 以外のファイルは無視する。

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use super::{CloudEntry, CloudStorage};
use crate::client::{DeviceClient, Progress};
use crate::error::{Error, Result};
use crate::model::{Entry, EntryType, ROOT_FOLDER_ID, format_utc};

/// 前回の同期のあと、端末とクラウドの両方にあった項目と、そのときの版。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncedItem {
    pub is_folder: bool,
    pub device: String,
    pub cloud: String,
}

/// 前回の同期の状態。端末と同期先の組み合わせごとに保存する。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncState {
    /// 同期先フォルダを識別する値 ([`super::CloudListing::root`])。
    #[serde(default)]
    pub root: String,
    /// 最後にすべての項目を同期できた日時 (UTC の ISO 8601)。
    #[serde(default)]
    pub last_synced: Option<String>,
    /// 相対パスごとの、前回の同期のあと両方にあった項目。
    #[serde(default)]
    pub synced: BTreeMap<String, SyncedItem>,
    /// 前回の同期のあとクラウドにあった項目 (相対パスと、フォルダかどうか)。ファイル一覧に表示する。
    #[serde(default)]
    pub cloud: BTreeMap<String, bool>,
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
    pub deleted_on_device: usize,
    pub deleted_on_cloud: usize,
    pub conflicts: usize,
    /// 同期しなかった項目 (片方ではフォルダ、もう片方ではファイルになっているなど)。
    pub skipped: Vec<String>,
}

/// 端末の項目の、ルートフォルダ (`Document`) からの相対パス。
pub fn device_path(entry: &Entry) -> Option<&str> {
    entry.entry_path.split_once('/').map(|(_, rest)| rest)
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
        // 同期先が変わった (Drive のフォルダを作り直した、別のアカウントにしたなど)。前回の状態のま
        // まだと、新しい同期先にないファイルを端末から削除してしまう。
        state.synced.clear();
        state.root = listing.root.clone();
    }
    let mut cl = CloudSide::new(listing.entries);
    let plan = plan(&dev.nodes(), &cl.nodes(), &state.synced);

    let work = WorkDir::new()?;
    let mut report = SyncReport { skipped: plan.skipped, ..Default::default() };
    let mut failed = BTreeSet::new();
    let mut result = Ok(());
    for (i, action) in plan.actions.iter().enumerate() {
        detail(action.describe());
        let mut ctx = Apply { device, cloud, dev: &mut dev, cl: &mut cl, work: &work, progress };
        if let Err(e) = ctx.apply(action, &mut report) {
            failed.extend(plan.actions[i..].iter().map(|a| a.path().to_string()));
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
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Action {
    CreateCloudFolder(String),
    CreateDeviceFolder(String),
    Upload { path: String, replace: bool },
    Download { path: String, replace: bool },
    Conflict(String),
    DeleteOnDevice(String),
    DeleteOnCloud(String),
}

impl Action {
    fn path(&self) -> &str {
        match self {
            Action::CreateCloudFolder(p)
            | Action::CreateDeviceFolder(p)
            | Action::Upload { path: p, .. }
            | Action::Download { path: p, .. }
            | Action::Conflict(p)
            | Action::DeleteOnDevice(p)
            | Action::DeleteOnCloud(p) => p,
        }
    }

    fn describe(&self) -> String {
        match self {
            Action::CreateCloudFolder(p) => format!("クラウドにフォルダを作成しています: {p}"),
            Action::CreateDeviceFolder(p) => format!("端末にフォルダを作成しています: {p}"),
            Action::Upload { path, .. } => format!("アップロードしています: {path}"),
            Action::Download { path, .. } => format!("ダウンロードしています: {path}"),
            Action::Conflict(p) => format!("両方で変更されたファイルを保存しています: {p}"),
            Action::DeleteOnDevice(p) => format!("端末から削除しています: {p}"),
            Action::DeleteOnCloud(p) => format!("クラウドから削除しています: {p}"),
        }
    }
}

struct Plan {
    actions: Vec<Action>,
    skipped: Vec<String>,
}

/// 前回の同期の状態 `synced` と今の一覧を比べて、行う操作を決める。操作の順番は、フォルダの作成
/// (浅い順)、ファイルの転送、ファイルの削除、フォルダの削除 (深い順)。
fn plan(
    device: &BTreeMap<String, Node>,
    cloud: &BTreeMap<String, Node>,
    synced: &BTreeMap<String, SyncedItem>,
) -> Plan {
    let paths: BTreeSet<&str> = device.keys().chain(cloud.keys()).map(String::as_str).collect();
    let mut creates = Vec::new();
    let mut transfers = Vec::new();
    let mut file_deletes = Vec::new();
    let mut folder_deletes = Vec::new();
    let mut skipped = Vec::new();
    let mut deleted_on_device: BTreeSet<&str> = BTreeSet::new();
    let mut deleted_on_cloud: BTreeSet<&str> = BTreeSet::new();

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
            (Some(d), None, Some(s)) if d.revision == s.device => {
                deleted_on_device.insert(p);
                file_deletes.push(Action::DeleteOnDevice(path));
            }
            (Some(_), None, _) => transfers.push(Action::Upload { path, replace: false }),
            (None, Some(c), Some(s)) if c.revision == s.cloud => {
                deleted_on_cloud.insert(p);
                file_deletes.push(Action::DeleteOnCloud(path));
            }
            (None, Some(_), _) => transfers.push(Action::Download { path, replace: false }),
            (None, None, _) => {}
        }
    }

    // 中のフォルダを先に決めるため、深い順に見る。
    for &p in paths.iter().rev() {
        let (d, c) = (device.get(p), cloud.get(p));
        let was_synced = synced.get(p).is_some_and(|s| s.is_folder);
        match (d, c) {
            (Some(d), None) if d.is_folder => {
                if was_synced && !has_survivor(device, &deleted_on_device, p) {
                    deleted_on_device.insert(p);
                    folder_deletes.push(Action::DeleteOnDevice(p.to_string()));
                } else {
                    creates.push(Action::CreateCloudFolder(p.to_string()));
                }
            }
            (None, Some(c)) if c.is_folder => {
                if was_synced && !has_survivor(cloud, &deleted_on_cloud, p) {
                    deleted_on_cloud.insert(p);
                    folder_deletes.push(Action::DeleteOnCloud(p.to_string()));
                } else {
                    creates.push(Action::CreateDeviceFolder(p.to_string()));
                }
            }
            _ => {}
        }
    }
    creates.reverse();

    let actions = creates.into_iter().chain(transfers).chain(file_deletes).chain(folder_deletes).collect();
    Plan { actions, skipped }
}

/// フォルダ `folder` の中に、削除しない項目があれば `true`。
fn has_survivor(nodes: &BTreeMap<String, Node>, deleted: &BTreeSet<&str>, folder: &str) -> bool {
    let prefix = format!("{folder}/");
    nodes.keys().any(|k| k.starts_with(&prefix) && !deleted.contains(k.as_str()))
}

/// 同期のあとの一覧から、次の同期で使う状態を作る。`failed` の項目は同期できていないので、前回の状
/// 態のままにする。
fn settle(
    state: &mut SyncState,
    device: &BTreeMap<String, Node>,
    cloud: &BTreeMap<String, Node>,
    failed: &BTreeSet<String>,
) {
    let old = std::mem::take(&mut state.synced);
    let paths: BTreeSet<&String> = device.keys().chain(cloud.keys()).chain(old.keys()).collect();
    for p in paths {
        if failed.contains(p) {
            if let Some(s) = old.get(p) {
                state.synced.insert(p.clone(), s.clone());
            }
            continue;
        }
        if let (Some(d), Some(c)) = (device.get(p), cloud.get(p))
            && d.is_folder == c.is_folder
        {
            let item = SyncedItem { is_folder: d.is_folder, device: d.revision.clone(), cloud: c.revision.clone() };
            state.synced.insert(p.clone(), item);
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
                (p.clone(), Node { is_folder: e.is_folder(), revision, size: e.file_size })
            })
            .collect()
    }

    fn get(&self, path: &str) -> Result<&Entry> {
        self.entries.get(path).ok_or_else(|| Error::Other(format!("端末に {path} が見つかりません")))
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
            .map(|(p, e)| (p.clone(), Node { is_folder: e.is_folder, revision: e.revision.clone(), size: e.size }))
            .collect()
    }

    fn get(&self, path: &str) -> Result<&CloudEntry> {
        self.entries.get(path).ok_or_else(|| Error::Cloud(format!("{path} が見つかりません")))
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
                let id = self.device.create_folder(&self.dev.folder_id(parent)?, name)?;
                let entry = Entry {
                    entry_id: id,
                    entry_name: name.to_string(),
                    entry_type: EntryType::Folder,
                    entry_path: format!("Document/{path}"),
                    ..Default::default()
                };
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
            Action::DeleteOnDevice(path) => {
                let entry = self.dev.get(path)?;
                if !entry.is_folder() {
                    report.deleted_on_device += 1;
                }
                self.device.delete(entry)?;
            }
            Action::DeleteOnCloud(path) => {
                let entry = self.cl.get(path)?;
                if !entry.is_folder {
                    report.deleted_on_cloud += 1;
                }
                self.cloud.delete(entry)?;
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
        Node { is_folder: false, revision: rev.into(), size: Some(size) }
    }

    fn folder() -> Node {
        Node { is_folder: true, revision: String::new(), size: None }
    }

    fn nodes(items: &[(&str, Node)]) -> BTreeMap<String, Node> {
        items.iter().map(|(p, n)| (p.to_string(), n.clone())).collect()
    }

    fn synced(items: &[(&str, bool, &str, &str)]) -> BTreeMap<String, SyncedItem> {
        items
            .iter()
            .map(|(p, f, d, c)| {
                (p.to_string(), SyncedItem { is_folder: *f, device: d.to_string(), cloud: c.to_string() })
            })
            .collect()
    }

    fn upload(p: &str, replace: bool) -> Action {
        Action::Upload { path: p.into(), replace }
    }

    fn download(p: &str, replace: bool) -> Action {
        Action::Download { path: p.into(), replace }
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
    fn deletions_go_to_the_other_side_unless_changed() {
        let device = nodes(&[("gone-on-cloud.pdf", file("d", 1)), ("edited.pdf", file("d2", 1))]);
        let cloud = nodes(&[("gone-on-device.pdf", file("c", 1))]);
        let state = synced(&[
            ("gone-on-cloud.pdf", false, "d", "c"),
            ("gone-on-device.pdf", false, "d", "c"),
            ("edited.pdf", false, "d", "c"),
        ]);
        assert_eq!(
            plan(&device, &cloud, &state).actions,
            vec![
                upload("edited.pdf", false),
                Action::DeleteOnDevice("gone-on-cloud.pdf".into()),
                Action::DeleteOnCloud("gone-on-device.pdf".into()),
            ]
        );
    }

    #[test]
    fn deleted_folder_is_kept_when_it_has_new_files() {
        // 端末で A と A/B を削除したが、そのあとクラウドの A/B に新しいファイルが入った。
        let device = nodes(&[]);
        let cloud = nodes(&[
            ("A", folder()),
            ("A/B", folder()),
            ("A/B/new.pdf", file("c", 1)),
            ("A (2)", folder()),
            ("A/old.pdf", file("c", 1)),
        ]);
        let state = synced(&[
            ("A", true, "", ""),
            ("A/B", true, "", ""),
            ("A (2)", true, "", ""),
            ("A/old.pdf", false, "d", "c"),
        ]);
        assert_eq!(
            plan(&device, &cloud, &state).actions,
            vec![
                Action::CreateDeviceFolder("A".into()),
                Action::CreateDeviceFolder("A/B".into()),
                download("A/B/new.pdf", false),
                Action::DeleteOnCloud("A/old.pdf".into()),
                Action::DeleteOnCloud("A (2)".into()),
            ]
        );
    }

    #[test]
    fn deleted_folder_is_deleted_with_its_contents() {
        let device = nodes(&[("A", folder()), ("A/B", folder()), ("A/B/x.pdf", file("d", 1))]);
        let cloud = nodes(&[]);
        let state = synced(&[("A", true, "", ""), ("A/B", true, "", ""), ("A/B/x.pdf", false, "d", "c")]);
        assert_eq!(
            plan(&device, &cloud, &state).actions,
            vec![
                Action::DeleteOnDevice("A/B/x.pdf".into()),
                Action::DeleteOnDevice("A/B".into()),
                Action::DeleteOnDevice("A".into()),
            ]
        );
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
}
