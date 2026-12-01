//! 端末の文書とクラウドストレージの同期。
//!
//! 同期の処理 ([`sync`]) はクラウドストレージの操作を [`CloudStorage`] を通してだけ行う。ほかのサー
//! ビス (iCloud など) に対応するときは、[`CloudStorage`] を実装すればよい。

pub mod google_drive;
mod sync;

use std::path::Path;

pub use sync::{SyncReport, SyncState, SyncedItem, device_path, sync};

use crate::client::Progress;
use crate::error::Result;

/// 同期先フォルダの中の項目。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloudEntry {
    /// サービスでの ID。
    pub id: String,
    /// 同期先フォルダからの相対パス (`Notes/a.pdf`)。区切りは `/`。
    pub path: String,
    pub is_folder: bool,
    pub size: Option<u64>,
    /// 内容が変わると変わる値 (MD5 や ETag など)。フォルダでは空でよい。
    pub revision: String,
}

impl CloudEntry {
    pub fn name(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or(&self.path)
    }
}

/// 同期先フォルダの中身。
pub struct CloudListing {
    /// 同期先フォルダそのものを識別する値。前回の同期と違えば、前回の同期の状態を使わない。
    pub root: String,
    /// フォルダはその中身より先に並べる。
    pub entries: Vec<CloudEntry>,
}

/// 同期先のクラウドストレージ。パスはすべて同期先フォルダからの相対パス。
pub trait CloudStorage: Send + Sync {
    /// 表示用のサービス名 (`Google Drive`)。
    fn name(&self) -> &str;

    /// 同期先フォルダ以下のすべての項目を列挙する。同期先フォルダがなければ作成する。
    fn list(&self) -> Result<CloudListing>;

    /// `path` にフォルダを作成する。親フォルダは作成済みか [`CloudStorage::list`] で見つけたもの。
    fn create_folder(&self, path: &str) -> Result<CloudEntry>;

    /// ローカルのファイルを `path` にアップロードする。`replace` を指定すると、その項目の内容を置き
    /// 換える。
    fn upload(&self, local: &Path, path: &str, replace: Option<&CloudEntry>, progress: &Progress)
    -> Result<CloudEntry>;

    /// ファイルを `dest` にダウンロードする。
    fn download(&self, entry: &CloudEntry, dest: &Path, progress: &Progress) -> Result<()>;

    /// 項目を削除する。サービスにゴミ箱があれば、そこに移す。
    fn delete(&self, entry: &CloudEntry) -> Result<()>;
}
