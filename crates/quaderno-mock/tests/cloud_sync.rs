//! モック端末とメモリ上のクラウドストレージを同期する。

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;
use std::sync::Mutex;

use quaderno_core::cloud::{CloudEntry, CloudListing, CloudStorage, SyncReport, SyncState, sync};
use quaderno_core::{DeviceAddress, DeviceClient, Error, ROOT_FOLDER_ID, Registration, Result, no_progress};
use quaderno_mock::MockDevice;

/// `(フォルダかどうか, 内容, 版)`。
type Item = (bool, Vec<u8>, u64);

/// パスごとに [`Item`] を持つクラウドストレージ。
#[derive(Default)]
struct MemoryCloud {
    items: Mutex<BTreeMap<String, Item>>,
    next_revision: Mutex<u64>,
}

impl MemoryCloud {
    fn put(&self, path: &str, data: &[u8]) {
        let mut next = self.next_revision.lock().unwrap();
        *next += 1;
        self.items.lock().unwrap().insert(path.into(), (false, data.to_vec(), *next));
    }

    fn folder(&self, path: &str) {
        self.items.lock().unwrap().insert(path.into(), (true, Vec::new(), 0));
    }

    fn files(&self) -> BTreeMap<String, Vec<u8>> {
        self.items.lock().unwrap().iter().filter(|(_, v)| !v.0).map(|(p, v)| (p.clone(), v.1.clone())).collect()
    }

    fn entry(&self, path: &str) -> CloudEntry {
        let items = self.items.lock().unwrap();
        let (is_folder, data, revision) = &items[path];
        CloudEntry {
            id: path.into(),
            path: path.into(),
            is_folder: *is_folder,
            size: (!is_folder).then_some(data.len() as u64),
            revision: revision.to_string(),
        }
    }

    fn require_parent(&self, path: &str) -> Result<()> {
        match path.rsplit_once('/') {
            Some((parent, _)) if !self.items.lock().unwrap().get(parent).is_some_and(|v| v.0) => {
                Err(Error::Cloud(format!("no parent folder for {path}")))
            }
            _ => Ok(()),
        }
    }
}

impl CloudStorage for MemoryCloud {
    fn name(&self) -> &str {
        "Memory"
    }

    fn list(&self) -> Result<CloudListing> {
        let paths: Vec<String> = self.items.lock().unwrap().keys().cloned().collect();
        Ok(CloudListing { root: "memory".into(), entries: paths.iter().map(|p| self.entry(p)).collect() })
    }

    fn create_folder(&self, path: &str) -> Result<CloudEntry> {
        self.require_parent(path)?;
        self.folder(path);
        Ok(self.entry(path))
    }

    fn upload(
        &self,
        local: &Path,
        path: &str,
        replace: Option<&CloudEntry>,
        _: &quaderno_core::Progress,
    ) -> Result<CloudEntry> {
        let data = std::fs::read(local)?;
        match replace {
            Some(e) => assert_eq!(e.path, path),
            None => {
                self.require_parent(path)?;
                assert!(!self.items.lock().unwrap().contains_key(path), "{path} already exists");
            }
        }
        self.put(path, &data);
        Ok(self.entry(path))
    }

    fn download(&self, entry: &CloudEntry, dest: &Path, _: &quaderno_core::Progress) -> Result<()> {
        std::fs::write(dest, &self.items.lock().unwrap()[&entry.path].1)?;
        Ok(())
    }

    fn delete(&self, entry: &CloudEntry) -> Result<()> {
        let prefix = format!("{}/", entry.path);
        self.items.lock().unwrap().retain(|p, _| p != &entry.path && !p.starts_with(&prefix));
        Ok(())
    }
}

fn run(client: &DeviceClient, cloud: &MemoryCloud, state: &mut SyncState) -> SyncReport {
    sync(client, cloud, state, &|_| {}, &no_progress()).expect("sync")
}

fn device_files(device: &MockDevice) -> BTreeMap<String, Vec<u8>> {
    device.documents().into_iter().map(|(p, d)| (p.strip_prefix("Document/").unwrap().to_string(), d)).collect()
}

fn files(items: &[(&str, &[u8])]) -> BTreeMap<String, Vec<u8>> {
    items.iter().map(|(p, d)| (p.to_string(), d.to_vec())).collect()
}

#[test]
fn two_way_sync() {
    // ほかの E2E テストと干渉しないアドレスを使う。
    let ip = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 3));
    let device = MockDevice::start(ip, "11223344").expect("start mock");
    let addr = DeviceAddress::new(ip, 0);
    let creds = Registration::start(&addr).unwrap().finish("11223344").expect("pairing");
    let client = DeviceClient::connect(addr, creds).expect("auth");

    let a = device.add_folder(ROOT_FOLDER_ID, "A");
    device.add_document(&a, "x.pdf", b"dev-x");
    device.add_document(ROOT_FOLDER_ID, "d.pdf", b"dev-d");
    device.add_folder(ROOT_FOLDER_ID, "empty");
    let cloud = MemoryCloud::default();
    cloud.folder("B");
    cloud.put("B/y.pdf", b"cloud-y");
    cloud.put("c.pdf", b"cloud-c");
    cloud.put("notes.txt", b"not a pdf");

    // 初めての同期で、片方にしかない項目をもう片方にコピーする。PDF 以外は端末に入れない。
    let mut state = SyncState::default();
    let report = run(&client, &cloud, &mut state);
    assert_eq!((report.uploaded, report.downloaded), (2, 2));
    let all = files(&[("A/x.pdf", b"dev-x"), ("B/y.pdf", b"cloud-y"), ("c.pdf", b"cloud-c"), ("d.pdf", b"dev-d")]);
    assert_eq!(device_files(&device), all);
    let mut with_notes = all.clone();
    with_notes.insert("notes.txt".into(), b"not a pdf".to_vec());
    assert_eq!(cloud.files(), with_notes);
    assert!(cloud.items.lock().unwrap()["empty"].0);
    assert!(state.last_synced.is_some());
    assert_eq!(state.cloud.get("B"), Some(&true));
    assert_eq!(run(&client, &cloud, &mut state), SyncReport::default());

    // クラウドでの変更を端末に、端末での削除をクラウドに反映する。
    cloud.put("c.pdf", b"cloud-c v2");
    let d = client.resolve_path("Document/d.pdf").unwrap();
    client.delete(&d).unwrap();
    let report = run(&client, &cloud, &mut state);
    assert_eq!((report.downloaded, report.deleted_on_cloud), (1, 1));
    assert_eq!(device_files(&device)["c.pdf"], b"cloud-c v2");
    assert!(!cloud.files().contains_key("d.pdf"));

    // 両方で変更したファイルは両方の版を残す。
    let x = client.resolve_path("Document/A/x.pdf").unwrap();
    client.delete(&x).unwrap();
    device.add_document(&a, "x.pdf", b"dev-x v2");
    cloud.put("A/x.pdf", b"cloud-x v2!");
    let report = run(&client, &cloud, &mut state);
    assert_eq!(report.conflicts, 1);
    let expected = files(&[
        ("A/x.pdf", b"dev-x v2"),
        ("A/x (クラウド).pdf", b"cloud-x v2!"),
        ("B/y.pdf", b"cloud-y"),
        ("c.pdf", b"cloud-c v2"),
    ]);
    assert_eq!(device_files(&device), expected);
    let mut with_notes = expected.clone();
    with_notes.insert("notes.txt".into(), b"not a pdf".to_vec());
    assert_eq!(cloud.files(), with_notes);
    assert_eq!(run(&client, &cloud, &mut state), SyncReport::default());

    // クラウドでフォルダごと削除すると、端末からも削除する。
    cloud.delete(&cloud.entry("B")).unwrap();
    let report = run(&client, &cloud, &mut state);
    assert_eq!(report.deleted_on_device, 1);
    assert!(!device.folders().contains(&"Document/B".to_string()));

    // 同期先が変わったら、前回の状態を使わない (端末のファイルを削除しない)。
    let other = MemoryCloud::default();
    let mut moved = state.clone();
    moved.root = "elsewhere".into();
    let report = run(&client, &other, &mut moved);
    assert_eq!(report.deleted_on_device, 0);
    assert_eq!(report.uploaded, 3);
}
