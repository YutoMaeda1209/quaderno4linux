//! 端末の文書とクラウドストレージの同期: 同期の設定と設定ダイアログ、同期の実行、ファイル一覧のマーク。
//!
//! * [`storage`] – 同期先のクラウドストレージの抽象化 ([`CloudStorage`])
//! * [`sync`] – 端末とクラウドストレージの双方向同期
//! * [`google_drive`] – Google Drive の [`CloudStorage`] と OAuth の認可

mod google_drive;
mod storage;
mod sync;
#[cfg(test)]
mod sync_e2e;

use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context as _;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::dialog::DialogButtonProps;
use gpui_kit::component::form::{field, v_form};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme, Disableable, Icon, IconName, Sizable, WindowExt, h_flex, v_flex};
use gpui_kit::{AnyElement, App, Context, Entity, Window, div, prelude::*, px};
use quaderno_core::{Entry, format_date};
use serde::{Deserialize, Serialize};

use self::google_drive::{Authorization, GoogleDrive, OAuthClient};
use self::storage::CloudStorage;
use self::sync::SyncReport;
pub use self::sync::SyncState;
use crate::app::{Connection, QuadernoApp};

const SETTINGS_FILE: &str = "sync.json";
const DEFAULT_FOLDER: &str = "/Quaderno";
/// Google Cloud コンソールの、OAuth クライアントを作成するページ。
const GOOGLE_CREDENTIALS_URL: &str = "https://console.cloud.google.com/apis/credentials";
/// ブラウザで許可してもらうのを待つ時間。
const AUTHORIZATION_TIMEOUT: Duration = Duration::from_secs(300);

/// 同期先のサービス。ほかのサービスに対応するときは、ここに追加して [`SyncSettings::storage`] で
/// [`CloudStorage`] を作る。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    #[default]
    GoogleDrive,
}

impl Provider {
    pub fn label(self) -> &'static str {
        match self {
            Provider::GoogleDrive => "Google Drive",
        }
    }

    /// 同期の状態のファイル名に使う。
    fn key(self) -> &'static str {
        match self {
            Provider::GoogleDrive => "google-drive",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GoogleDriveSettings {
    pub client_id: String,
    pub client_secret: String,
    /// 同期先フォルダ (`/Quaderno`)。
    pub folder: String,
    /// Google アカウントと連携すると受け取る。
    pub refresh_token: Option<String>,
}

impl Default for GoogleDriveSettings {
    fn default() -> Self {
        Self {
            client_id: String::new(),
            client_secret: String::new(),
            folder: DEFAULT_FOLDER.into(),
            refresh_token: None,
        }
    }
}

/// 同期の設定。`~/.config/quaderno4linux/sync.json` に保存する。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SyncSettings {
    pub enabled: bool,
    /// 端末に接続するたびに同期する。
    pub sync_on_connect: bool,
    pub provider: Provider,
    pub google_drive: GoogleDriveSettings,
}

impl SyncSettings {
    pub fn load(config_dir: &Path) -> Self {
        let path = config_dir.join(SETTINGS_FILE);
        match std::fs::read(&path) {
            Ok(data) => serde_json::from_slice(&data).unwrap_or_else(|e| {
                log::warn!("同期の設定 ({}) を読み込めません: {e}", path.display());
                Self::default()
            }),
            Err(_) => Self::default(),
        }
    }

    /// クライアントシークレットとトークンを含むので、所有者だけが読めるようにする。
    fn save(&self, config_dir: &Path) -> anyhow::Result<()> {
        std::fs::create_dir_all(config_dir)?;
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(config_dir.join(SETTINGS_FILE))?;
        f.write_all(&serde_json::to_vec_pretty(self)?)?;
        Ok(())
    }

    fn linked(&self) -> bool {
        match self.provider {
            Provider::GoogleDrive => self.google_drive.refresh_token.is_some(),
        }
    }

    /// 同期できる状態なら `true`。
    pub fn ready(&self) -> bool {
        self.enabled && self.linked()
    }

    fn folder(&self) -> &str {
        match self.provider {
            Provider::GoogleDrive => &self.google_drive.folder,
        }
    }

    fn storage(&self) -> anyhow::Result<Box<dyn CloudStorage>> {
        match self.provider {
            Provider::GoogleDrive => {
                let s = &self.google_drive;
                let token = s.refresh_token.clone().context("Google アカウントと連携していません")?;
                let client = OAuthClient { client_id: s.client_id.clone(), client_secret: s.client_secret.clone() };
                Ok(Box::new(GoogleDrive::new(client, token, s.folder.clone())?))
            }
        }
    }

    /// 同期の状態の保存先。端末、サービス、同期先フォルダの組み合わせごとに分ける。どれかが違う状態を
    /// 使うと、同期先にないファイルを削除されたものとみなしてしまう。
    fn state_path(&self, device_id: &str) -> Option<PathBuf> {
        let name =
            format!("{}-{}-{}.json", self.provider.key(), file_name_part(device_id), file_name_part(self.folder()));
        Some(dirs::state_dir()?.join("quaderno4linux").join("sync").join(name))
    }
}

fn file_name_part(s: &str) -> String {
    s.chars().map(|c| if c.is_alphanumeric() || c == '-' { c } else { '_' }).collect()
}

/// 同期先フォルダの入力を `/a/b` の形にそろえる。空ならルートではなく既定のフォルダにする。
fn normalize_folder(input: &str) -> String {
    let parts: Vec<&str> = input.split('/').map(str::trim).filter(|s| !s.is_empty()).collect();
    if parts.is_empty() { DEFAULT_FOLDER.into() } else { format!("/{}", parts.join("/")) }
}

/// 前回の同期のあとクラウドにあり、端末の現在のフォルダにない項目。端末の操作の対象にはせず、ファ
/// イル一覧の端末の項目のあとに表示するだけにする。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloudOnlyItem {
    pub name: String,
    pub is_folder: bool,
}

impl QuadernoApp {
    /// 接続中の端末の、前回の同期の状態を読み込む。同期がオフなら読み込まない (一覧にマークを出さ
    /// ない)。
    pub fn reload_sync_state(&mut self) {
        self.sync_state = match &self.connection {
            Connection::Connected { device_id, .. } if self.sync_settings.enabled => {
                self.sync_settings.state_path(device_id).map(|path| {
                    SyncState::load(&path).unwrap_or_else(|e| {
                        log::warn!("同期の状態 ({}) を読み込めません: {e}", path.display());
                        SyncState::default()
                    })
                })
            }
            _ => None,
        };
    }

    /// 現在のフォルダの、ルートからの相対パス (`A/B`)。
    fn current_relative_path(&self) -> String {
        self.path.iter().skip(1).map(|(_, name)| name.as_str()).collect::<Vec<_>>().join("/")
    }

    fn relative_path(&self, name: &str) -> String {
        let dir = self.current_relative_path();
        if dir.is_empty() { name.to_string() } else { format!("{dir}/{name}") }
    }

    /// クラウドにだけある項目 ([`QuadernoApp::cloud_only`]) を、今の同期の状態と端末の現在のフォルダ
    /// の項目から作り直す。
    pub fn update_cloud_only(&mut self) {
        self.cloud_only = match &self.sync_state {
            Some(state) => cloud_only_items(state, &self.current_relative_path(), &self.entries),
            None => Vec::new(),
        };
    }

    /// 端末の項目がクラウドにもあるか。同期がオフなら `None`。
    pub fn on_cloud(&self, entry: &Entry) -> Option<bool> {
        let state = self.sync_state.as_ref()?;
        Some(state.cloud.contains_key(&self.relative_path(&entry.entry_name)))
    }

    /// 接続した直後に、設定に従って同期する。
    pub fn sync_after_connect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reload_sync_state();
        self.update_cloud_only();
        if self.sync_settings.ready() && self.sync_settings.sync_on_connect {
            self.sync_now(window, cx);
        }
    }

    pub fn sync_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(client) = self.require_client(window, cx) else { return };
        if !self.sync_settings.ready() {
            let message = format!(
                "同期の設定で {} との同期をオンにし、アカウントと連携してください",
                self.sync_settings.provider.label()
            );
            self.notify_warning(message, window, cx);
            return;
        }
        let Connection::Connected { device_id, .. } = &self.connection else { return };
        let settings = self.sync_settings.clone();
        let Some(state_path) = settings.state_path(device_id) else {
            self.notify_error("同期できません", "同期の状態の保存先を決められません", window, cx);
            return;
        };
        self.run_task(
            format!("{} と同期しています", settings.provider.label()),
            window,
            cx,
            move |progress| {
                let storage = settings.storage()?;
                let mut state = SyncState::load(&state_path)?;
                let detail = {
                    let progress = progress.clone();
                    move |d: String| progress.set_detail(d)
                };
                let result = sync::sync(&client, storage.as_ref(), &mut state, &detail, &progress.callback());
                // 失敗しても、それまでに同期できた分を残す。
                state.save(&state_path).context("同期の状態を保存できません")?;
                Ok((result?, state))
            },
            |this, result, window, cx| {
                match result {
                    Ok((report, state)) => {
                        this.sync_state = Some(state);
                        this.notify_success(report_summary(&report), window, cx);
                        if !report.skipped.is_empty() {
                            log::warn!("同期しなかった項目: {}", report.skipped.join(", "));
                            let message = format!(
                                "端末とクラウドでフォルダとファイルが食い違っている {} 件の項目は同期しませんでした",
                                report.skipped.len()
                            );
                            this.notify_warning(message, window, cx);
                        }
                    }
                    Err(e) => {
                        this.reload_sync_state();
                        this.notify_error("同期に失敗しました", &e, window, cx);
                    }
                }
                this.refresh(window, cx);
            },
        );
    }

    /// 同期の設定ダイアログ。
    pub fn open_sync_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let form = SyncForm::new(&self.sync_settings, window, cx);
        let view = cx.entity();
        window.open_alert_dialog(cx, move |dialog, _, cx| {
            let form = form.clone();
            let content = form.render(&view, cx);
            let view = view.clone();
            dialog
                .title("同期の設定")
                .width(px(560.))
                .child(content)
                .confirm()
                .button_props(DialogButtonProps::default().ok_text("保存").cancel_text("キャンセル"))
                .on_ok(move |_, window, cx| {
                    view.update(cx, |this, cx| this.save_sync_settings(&form, window, cx));
                    true
                })
        });
    }

    fn save_sync_settings(&mut self, form: &SyncForm, window: &mut Window, cx: &mut Context<Self>) {
        let current = &self.sync_settings;
        let client_id = form.client_id.read(cx).value().trim().to_string();
        let client_secret = form.client_secret.read(cx).value().trim().to_string();
        // 連携は OAuth クライアントごとなので、クライアントを変えたら連携し直してもらう。
        let refresh_token =
            if client_id == current.google_drive.client_id && client_secret == current.google_drive.client_secret {
                current.google_drive.refresh_token.clone()
            } else {
                None
            };
        let new = SyncSettings {
            enabled: *form.enabled.read(cx),
            sync_on_connect: *form.sync_on_connect.read(cx),
            provider: current.provider,
            google_drive: GoogleDriveSettings {
                client_id,
                client_secret,
                folder: normalize_folder(&form.folder.read(cx).value()),
                refresh_token,
            },
        };
        if new == *current {
            return;
        }
        if let Err(e) = new.save(self.store.dir()) {
            self.notify_error("同期の設定を保存できませんでした", &e, window, cx);
            return;
        }
        self.sync_settings = new;
        self.reload_sync_state();
        self.update_cloud_only();
        self.notify_success("同期の設定を保存しました", window, cx);
    }

    /// ブラウザで Google アカウントへのアクセスを許可してもらい、受け取ったトークンを保存する。
    fn link_google_account(&mut self, form: &SyncForm, window: &mut Window, cx: &mut Context<Self>) {
        let client = OAuthClient {
            client_id: form.client_id.read(cx).value().trim().to_string(),
            client_secret: form.client_secret.read(cx).value().trim().to_string(),
        };
        if client.client_id.is_empty() || client.client_secret.is_empty() {
            self.notify_warning("クライアント ID とクライアントシークレットを入力してください", window, cx);
            return;
        }
        let auth = match Authorization::start(client.clone()) {
            Ok(auth) => auth,
            Err(e) => {
                self.notify_error("Google アカウントと連携できませんでした", &e, window, cx);
                return;
            }
        };
        let url = auth.url().to_string();
        let linked = form.linked.clone();
        let started = self.run_task(
            "ブラウザで Google アカウントへのアクセスを許可してください",
            window,
            cx,
            move |_| auth.finish(AUTHORIZATION_TIMEOUT),
            move |this, result, window, cx| match result {
                Ok(token) => {
                    let mut settings = this.sync_settings.clone();
                    settings.google_drive.client_id = client.client_id;
                    settings.google_drive.client_secret = client.client_secret;
                    settings.google_drive.refresh_token = Some(token);
                    if let Err(e) = settings.save(this.store.dir()) {
                        this.notify_error("同期の設定を保存できませんでした", &e, window, cx);
                        return;
                    }
                    this.sync_settings = settings;
                    linked.update(cx, |v, cx| {
                        *v = true;
                        cx.notify();
                    });
                    this.notify_success("Google アカウントと連携しました", window, cx);
                }
                Err(e) => this.notify_error("Google アカウントと連携できませんでした", &e, window, cx),
            },
        );
        if started {
            cx.open_url(&url);
        }
    }

    fn unlink_google_account(&mut self, form: &SyncForm, window: &mut Window, cx: &mut Context<Self>) {
        let mut settings = self.sync_settings.clone();
        settings.google_drive.refresh_token = None;
        if let Err(e) = settings.save(self.store.dir()) {
            self.notify_error("同期の設定を保存できませんでした", &e, window, cx);
            return;
        }
        self.sync_settings = settings;
        form.linked.update(cx, |v, cx| {
            *v = false;
            cx.notify();
        });
        self.notify_success("Google アカウントとの連携を解除しました", window, cx);
    }

    /// サイドバーの「クラウド同期」の中身。
    pub fn render_sync_section(&self, busy: bool, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let settings = &self.sync_settings;
        let status = if !settings.enabled {
            "オフ".to_string()
        } else if !settings.linked() {
            format!("{}: アカウントと連携していません", settings.provider.label())
        } else {
            let last = match self.sync_state.as_ref().and_then(|s| s.last_synced.as_deref()) {
                Some(date) => format!(" · 最終同期 {} (UTC)", format_date(date)),
                None => String::new(),
            };
            format!("{} の {}{last}", settings.provider.label(), settings.folder())
        };
        let can_sync = !busy && self.client().is_some() && settings.ready();
        v_flex().gap_2().child(div().text_xs().text_color(theme.muted_foreground).child(status)).child(
            h_flex()
                .gap_2()
                .child(
                    Button::new("sync-now")
                        .label("今すぐ同期")
                        .icon(IconName::RefreshCw)
                        .small()
                        .outline()
                        .disabled(!can_sync)
                        .on_click(cx.listener(|this, _, window, cx| this.sync_now(window, cx))),
                )
                .child(
                    Button::new("sync-settings")
                        .label("設定")
                        .icon(IconName::Settings)
                        .small()
                        .ghost()
                        .disabled(busy)
                        .on_click(cx.listener(|this, _, window, cx| this.open_sync_settings(window, cx))),
                ),
        )
    }
}

/// 名前の横に表示する、端末とクラウドのそれぞれに項目があるかを示すマーク。
pub fn presence_marks(row_ix: usize, device: bool, cloud: bool, cx: &App) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let mark = |id: &'static str, icon: gpui_kit::assets::IconName, present: bool, place: &'static str| {
        let tooltip = format!("{place}に{}", if present { "あります" } else { "ありません" });
        div()
            .id((id, row_ix))
            .flex_shrink_0()
            .child(
                Icon::new(icon)
                    .small()
                    .text_color(if present { theme.primary } else { theme.muted_foreground })
                    .when(!present, |icon| icon.opacity(0.35)),
            )
            .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
    };
    h_flex().flex_shrink_0().gap_1().child(mark("on-device", gpui_kit::assets::IconName::Tablet, device, "端末")).child(
        mark(
            "on-cloud",
            if cloud { gpui_kit::assets::IconName::Cloud } else { gpui_kit::assets::IconName::CloudOff },
            cloud,
            "クラウド",
        ),
    )
}

/// 前回の同期のあとクラウドにあった項目のうち、フォルダ `dir` (ルートからの相対パス) の直下にあり、
/// 端末のそのフォルダの項目 `device` にないもの。フォルダを先に、名前の順に並べる。
fn cloud_only_items(state: &SyncState, dir: &str, device: &[Entry]) -> Vec<CloudOnlyItem> {
    let prefix = if dir.is_empty() { String::new() } else { format!("{dir}/") };
    let mut items: Vec<CloudOnlyItem> = state
        .cloud
        .iter()
        .filter_map(|(path, &is_folder)| {
            let name = path.strip_prefix(&prefix)?;
            (!name.contains('/') && !device.iter().any(|e| e.entry_name == name))
                .then(|| CloudOnlyItem { name: name.to_string(), is_folder })
        })
        .collect();
    items.sort_by(|a, b| b.is_folder.cmp(&a.is_folder).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
    items
}

fn report_summary(report: &SyncReport) -> String {
    let parts: Vec<String> = [
        (report.uploaded, "クラウドに保存"),
        (report.downloaded, "端末に保存"),
        (report.deleted_on_cloud, "クラウドから削除"),
        (report.deleted_on_device, "端末から削除"),
        (report.conflicts, "両方で変更 (両方の版を保存)"),
    ]
    .into_iter()
    .filter(|(n, _)| *n > 0)
    .map(|(n, label)| format!("{label} {n} 件"))
    .collect();
    if parts.is_empty() {
        "同期しました (変更はありません)".into()
    } else {
        format!("同期しました ({})", parts.join("、"))
    }
}

/// 同期の設定ダイアログの入力欄。
#[derive(Clone)]
struct SyncForm {
    enabled: Entity<bool>,
    sync_on_connect: Entity<bool>,
    client_id: Entity<InputState>,
    client_secret: Entity<InputState>,
    folder: Entity<InputState>,
    linked: Entity<bool>,
}

impl SyncForm {
    fn new(settings: &SyncSettings, window: &mut Window, cx: &mut Context<QuadernoApp>) -> Self {
        let s = &settings.google_drive;
        let mut input = |value: &str, placeholder: &'static str, masked: bool| {
            let value = value.to_string();
            cx.new(|cx| InputState::new(window, cx).placeholder(placeholder).masked(masked).default_value(value))
        };
        let client_id = input(&s.client_id, "xxxxxxxx.apps.googleusercontent.com", false);
        let client_secret = input(&s.client_secret, "", true);
        let folder = input(&s.folder, DEFAULT_FOLDER, false);
        Self {
            enabled: cx.new(|_| settings.enabled),
            sync_on_connect: cx.new(|_| settings.sync_on_connect),
            client_id,
            client_secret,
            folder,
            linked: cx.new(|_| settings.linked()),
        }
    }

    fn render(&self, view: &Entity<QuadernoApp>, cx: &App) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let switch = |id: &'static str, value: &Entity<bool>| {
            let value = value.clone();
            Switch::new(id).checked(*value.read(cx)).on_click(move |checked, _, cx| {
                let checked = *checked;
                value.update(cx, |v, cx| {
                    *v = checked;
                    cx.notify();
                })
            })
        };
        let linked = *self.linked.read(cx);
        let account = {
            let (view, form) = (view.clone(), self.clone());
            let button = if linked {
                Button::new("google-unlink").label("連携を解除").small().ghost().on_click(move |_, window, cx| {
                    view.update(cx, |this, cx| this.unlink_google_account(&form, window, cx))
                })
            } else {
                Button::new("google-link").label("Google アカウントと連携").small().outline().on_click(
                    move |_, window, cx| view.update(cx, |this, cx| this.link_google_account(&form, window, cx)),
                )
            };
            h_flex()
                .gap_2()
                .child(div().text_sm().child(if linked { "連携済み" } else { "連携していません" }))
                .child(button)
        };
        let console = Button::new("google-console")
            .label("Google Cloud コンソールを開く")
            .small()
            .ghost()
            .on_click(|_, _, cx| cx.open_url(GOOGLE_CREDENTIALS_URL));
        let note = v_flex()
            .gap_1()
            .text_xs()
            .text_color(muted)
            .child(
                "Google Cloud コンソールで Google Drive API を有効にし、種類が「デスクトップ アプリ」の OAuth \
                 クライアントを作成して、その ID とシークレットを入力してください。",
            )
            .child(h_flex().child(console));

        v_flex()
            .gap_3()
            .child(
                v_form()
                    .child(
                        field().label("Google Drive").child(
                            h_flex()
                                .gap_2()
                                .child(switch("sync-enabled", &self.enabled))
                                .child(div().text_sm().child("端末の文書を Google Drive と同期する")),
                        ),
                    )
                    .child(field().label("クライアント ID").child(Input::new(&self.client_id)))
                    .child(
                        field().label("クライアントシークレット").child(Input::new(&self.client_secret).mask_toggle()),
                    )
                    .child(field().label("Google アカウント").child(account))
                    .child(
                        field()
                            .label("同期先フォルダ")
                            .description("Google Drive のマイドライブからのパス。なければ作成します")
                            .child(Input::new(&self.folder)),
                    )
                    .child(
                        field().label("自動で同期").child(
                            h_flex()
                                .gap_2()
                                .child(switch("sync-on-connect", &self.sync_on_connect))
                                .child(div().text_sm().child("端末に接続するたびに同期する")),
                        ),
                    ),
            )
            .child(note)
            .child(div().text_xs().text_color(muted).child(
                "どちらかで削除したファイルは、もう片方からも削除します。Google Drive ではゴミ箱に移すので、\
                 Drive のゴミ箱から戻せます。",
            ))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_folders() {
        assert_eq!(normalize_folder(" Quaderno/ "), "/Quaderno");
        assert_eq!(normalize_folder("/a//b/"), "/a/b");
        assert_eq!(normalize_folder("/"), DEFAULT_FOLDER);
    }

    #[test]
    fn settings_round_trip() {
        let dir = std::env::temp_dir().join(format!("quaderno4linux-test-{}", std::process::id()));
        let mut settings = SyncSettings { enabled: true, ..Default::default() };
        settings.google_drive.refresh_token = Some("token".into());
        settings.save(&dir).unwrap();
        assert_eq!(SyncSettings::load(&dir), settings);
        assert!(settings.ready());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn lists_cloud_only_items_in_the_folder() {
        let cloud = [("A", true), ("A/x.pdf", false), ("A/sub", true), ("A/sub/y.pdf", false), ("A/z.pdf", false)];
        let state = SyncState { cloud: cloud.map(|(p, f)| (p.to_string(), f)).into(), ..Default::default() };
        let device: Vec<Entry> = serde_json::from_str(
            r#"[{"entry_id": "1", "entry_name": "x.pdf", "entry_type": "document", "entry_path": "Document/A/x.pdf"}]"#,
        )
        .unwrap();
        let items = cloud_only_items(&state, "A", &device);
        let item = |name: &str, is_folder| CloudOnlyItem { name: name.into(), is_folder };
        assert_eq!(items, vec![item("sub", true), item("z.pdf", false)]);
        assert_eq!(cloud_only_items(&state, "", &[]), vec![item("A", true)]);
    }

    #[test]
    fn missing_settings_use_defaults() {
        let settings: SyncSettings = serde_json::from_str("{\"enabled\": true}").unwrap();
        assert_eq!(settings.google_drive.folder, DEFAULT_FOLDER);
        assert!(!settings.ready());
    }
}
