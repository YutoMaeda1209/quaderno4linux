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

use self::google_drive::{Authorization, GoogleDrive, ImportReport, OAuthClient};
use self::storage::CloudStorage;
use self::sync::SyncReport;
pub use self::sync::SyncState;
use crate::app::{Connection, QuadernoApp};

const SETTINGS_FILE: &str = "sync.json";
const DEFAULT_FOLDER: &str = "/Quaderno";
const NO_BUILT_IN_CLIENT: &str =
    "このビルドには Google の OAuth クライアントが組み込まれていないため、Google Drive と連携できません";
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
    /// 同期先フォルダ (`/Quaderno`)。
    pub folder: String,
    /// Google アカウントと連携すると受け取る。
    pub refresh_token: Option<String>,
    /// アップロードで置き換える前の版を、期限なしで Drive に残す。
    pub keep_revisions: bool,
}

impl Default for GoogleDriveSettings {
    fn default() -> Self {
        Self { folder: DEFAULT_FOLDER.into(), refresh_token: None, keep_revisions: false }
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

    /// トークンを含むので、所有者だけが読めるようにする。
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
                let client = OAuthClient::built_in().context(NO_BUILT_IN_CLIENT)?;
                Ok(Box::new(GoogleDrive::new(client, token, s.folder.clone(), s.keep_revisions)?))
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

    /// 現在のフォルダの `name` の、一覧に表示する同期の状態。同期がオフなら `None`。
    pub fn sync_marks(&self, name: &str, on_device: bool) -> Option<SyncMarks> {
        let state = self.sync_state.as_ref()?;
        let path = self.relative_path(name);
        let dir = self.current_relative_path();
        Some(SyncMarks {
            device: on_device,
            cloud: state.cloud.contains_key(&path),
            deleted_on_device: !on_device && state.deleted_on_device(&path),
            included: !state.is_excluded(&path),
            folder_excluded: !dir.is_empty() && state.is_excluded(&dir),
        })
    }

    /// クラウドにだけある項目を開こうとしたとき。端末から削除した項目なら、端末に戻すか尋ねる。
    pub fn open_cloud_only(&mut self, item: CloudOnlyItem, window: &mut Window, cx: &mut Context<Self>) {
        let path = self.relative_path(&item.name);
        let deleted = self.sync_state.as_ref().is_some_and(|s| s.deleted_on_device(&path));
        if !deleted {
            let message = format!("「{}」はクラウドにだけあります。次の同期で端末に保存されます", item.name);
            self.notify_warning(message, window, cx);
            return;
        }
        let what = if item.is_folder { "フォルダとその中身" } else { "ファイル" };
        let message = format!(
            "端末から削除した{what}「{}」を、{} から端末にダウンロードします。",
            item.name,
            self.sync_settings.provider.label()
        );
        self.confirm("端末に戻す", message, "戻す", false, window, cx, move |this, window, cx| {
            this.restore_to_device(&path, window, cx)
        });
    }

    /// 端末から削除した項目 `path` を、同期して端末に戻す。
    fn restore_to_device(&mut self, path: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            self.notify_warning("別の処理を実行中です。完了までお待ちください", window, cx);
            return;
        }
        let Connection::Connected { device_id, .. } = &self.connection else { return };
        let Some(state_path) = self.sync_settings.state_path(device_id) else { return };
        let Some(state) = self.sync_state.as_mut() else { return };
        state.restore(path);
        if let Err(e) = state.save(&state_path) {
            self.notify_error("端末に戻せませんでした", &e, window, cx);
            return;
        }
        self.sync_now(window, cx);
    }

    /// 現在のフォルダの `name` を同期するかを切り替え、すぐに保存する。
    pub fn set_sync_included(&mut self, name: &str, included: bool, window: &mut Window, cx: &mut Context<Self>) {
        // 同期中に変えると、同期の終わりに保存する状態で上書きされてしまう。
        if self.busy.is_some() {
            self.notify_warning("別の処理を実行中です。完了までお待ちください", window, cx);
            return;
        }
        let Connection::Connected { device_id, .. } = &self.connection else { return };
        let Some(state_path) = self.sync_settings.state_path(device_id) else { return };
        let path = self.relative_path(name);
        let Some(state) = self.sync_state.as_mut() else { return };
        if included {
            state.excluded.remove(&path);
        } else {
            state.excluded.insert(path);
        }
        if let Err(e) = state.save(&state_path) {
            self.notify_error("同期の設定を保存できませんでした", &e, window, cx);
        }
        cx.notify();
    }

    /// 接続した直後に、設定に従って同期する。
    pub fn sync_after_connect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reload_sync_state();
        self.update_cloud_only();
        if self.sync_settings.ready() && self.sync_settings.sync_on_connect {
            self.sync_now(window, cx);
        }
    }

    /// 同期する。削除はどちらにも反映しない。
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
        let new = SyncSettings {
            enabled: *form.enabled.read(cx),
            sync_on_connect: *form.sync_on_connect.read(cx),
            provider: current.provider,
            google_drive: GoogleDriveSettings {
                folder: normalize_folder(&form.folder.read(cx).value()),
                // 連携はダイアログのボタンでその場で保存している。
                refresh_token: current.google_drive.refresh_token.clone(),
                keep_revisions: *form.keep_revisions.read(cx),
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
        let Some(client) = OAuthClient::built_in() else {
            self.notify_warning(NO_BUILT_IN_CLIENT, window, cx);
            return;
        };
        let auth = match Authorization::start(client, false) {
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
                Ok(authorized) => {
                    if this.save_refresh_token(authorized.refresh_token, window, cx) {
                        linked.update(cx, |v, cx| {
                            *v = true;
                            cx.notify();
                        });
                        this.notify_success("Google アカウントと連携しました", window, cx);
                    }
                }
                Err(e) => this.notify_error("Google アカウントと連携できませんでした", &e, window, cx),
            },
        );
        if started {
            cx.open_url(&url);
        }
    }

    /// Google アカウントとの連携で受け取ったトークンを保存する。保存できたら `true`。
    fn save_refresh_token(&mut self, token: String, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let mut settings = self.sync_settings.clone();
        settings.google_drive.refresh_token = Some(token);
        if let Err(e) = settings.save(self.store.dir()) {
            self.notify_error("同期の設定を保存できませんでした", &e, window, cx);
            return false;
        }
        self.sync_settings = settings;
        true
    }

    /// ブラウザの Google Picker で Drive の PDF を選んでもらい、同期先フォルダにコピーする。`drive.file`
    /// ではこのアプリが作ったファイルしか見えないため。端末に接続していれば、続けて同期して端末にも入
    /// れる。
    pub fn import_from_drive(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.sync_settings.ready() {
            self.notify_warning(
                "同期の設定で Google Drive との同期をオンにし、アカウントと連携してください",
                window,
                cx,
            );
            return;
        }
        let Some(client) = OAuthClient::built_in() else {
            self.notify_warning(NO_BUILT_IN_CLIENT, window, cx);
            return;
        };
        let auth = match Authorization::start(client.clone(), true) {
            Ok(auth) => auth,
            Err(e) => {
                self.notify_error("Google Drive から取り込めませんでした", &e, window, cx);
                return;
            }
        };
        let url = auth.url().to_string();
        let folder = self.sync_settings.google_drive.folder.clone();
        let keep_revisions = self.sync_settings.google_drive.keep_revisions;
        let started = self.run_task(
            "ブラウザで取り込む PDF を選んでください",
            window,
            cx,
            move |progress| {
                let authorized = auth.finish(AUTHORIZATION_TIMEOUT)?;
                progress.set_detail(format!("Google Drive の {folder} にコピーしています"));
                let drive = GoogleDrive::new(client, authorized.refresh_token.clone(), folder.clone(), keep_revisions)?;
                let report = drive.import(&authorized.picked_file_ids)?;
                Ok((authorized.refresh_token, folder, report))
            },
            |this, result, window, cx| match result {
                Ok((token, folder, report)) => {
                    // Picker を開いたときの認可で新しいトークンを受け取っているので、置き換える。
                    this.save_refresh_token(token, window, cx);
                    this.notify_import(&folder, &report, window, cx);
                    if report.imported > 0 && this.client().is_some() {
                        this.sync_now(window, cx);
                    }
                }
                Err(e) => this.notify_error("Google Drive から取り込めませんでした", &e, window, cx),
            },
        );
        if started {
            cx.open_url(&url);
        }
    }

    fn notify_import(&mut self, folder: &str, report: &ImportReport, window: &mut Window, cx: &mut Context<Self>) {
        if report.imported > 0 {
            let message = if self.client().is_some() {
                format!("{} 件を Google Drive の {folder} にコピーしました。続けて端末と同期します", report.imported)
            } else {
                format!(
                    "{} 件を Google Drive の {folder} にコピーしました。端末に接続して同期すると端末にも入ります",
                    report.imported
                )
            };
            self.notify_success(message, window, cx);
        }
        let mut skipped = Vec::new();
        if report.already_synced > 0 {
            skipped.push(format!("すでに同期先フォルダにある {} 件", report.already_synced));
        }
        if report.not_pdf > 0 {
            skipped.push(format!("PDF ではない {} 件", report.not_pdf));
        }
        if !skipped.is_empty() {
            self.notify_warning(format!("{}は取り込みませんでした", skipped.join("と、")), window, cx);
        } else if report.imported == 0 {
            self.notify_warning("ファイルが選ばれませんでした", window, cx);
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
        let import = match settings.provider {
            Provider::GoogleDrive => Button::new("import-from-drive")
                .label("Drive から取り込む")
                .icon(gpui_kit::assets::IconName::CloudDownload)
                .tooltip("Google Drive にある PDF を選んで、同期先フォルダにコピーします")
                .small()
                .ghost()
                .disabled(busy || !settings.ready())
                .on_click(cx.listener(|this, _, window, cx| this.import_from_drive(window, cx))),
        };
        v_flex()
            .gap_2()
            .child(div().text_xs().text_color(theme.muted_foreground).child(status))
            .child(
                h_flex().gap_2().child(
                    Button::new("sync-now")
                        .label("今すぐ同期")
                        .icon(IconName::RefreshCw)
                        .tooltip("端末で削除したファイルは、クラウドに残します")
                        .small()
                        .outline()
                        .disabled(!can_sync)
                        .on_click(cx.listener(|this, _, window, cx| this.sync_now(window, cx))),
                ),
            )
            .child(
                h_flex().gap_2().child(import).child(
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

/// 一覧に表示する、項目の同期の状態。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SyncMarks {
    pub device: bool,
    pub cloud: bool,
    /// 同期したあと端末から削除し、クラウドにだけ残っている。
    pub deleted_on_device: bool,
    /// 同期する項目か (その項目か、それを含むフォルダが同期しない設定になっていなければ `true`)。
    pub included: bool,
    /// 現在のフォルダが同期しない設定になっている。中の項目は個別に切り替えられない。
    pub folder_excluded: bool,
}

/// 名前の横に表示する、端末とクラウドのそれぞれに項目があるかを示すマークと、同期するかを切り替え
/// るスイッチ。
pub fn sync_marks(
    row_ix: usize,
    name: &str,
    marks: SyncMarks,
    app: Entity<QuadernoApp>,
    cx: &App,
) -> impl IntoElement + use<> {
    let busy = app.read(cx).busy.is_some();
    let name = name.to_string();
    let tooltip = if marks.folder_excluded {
        "フォルダごと同期しない設定です"
    } else if marks.included {
        "同期します。オフにすると、この項目を同期しません"
    } else {
        "同期しません。オンにすると、この項目を同期します"
    };
    let toggle = Switch::new(("sync-included", row_ix))
        .checked(marks.included)
        .small()
        .tooltip(tooltip)
        .disabled(busy || marks.folder_excluded)
        .on_click(move |checked, window, cx| {
            // 行のクリック (選択) として扱わない。
            cx.stop_propagation();
            let included = *checked;
            app.update(cx, |this, cx| this.set_sync_included(&name, included, window, cx));
        });
    h_flex().flex_shrink_0().gap_2().child(presence_marks(row_ix, marks, cx)).child(toggle)
}

/// 端末とクラウドのそれぞれに項目があるかを示すマーク。
fn presence_marks(row_ix: usize, marks: SyncMarks, cx: &App) -> impl IntoElement + use<> {
    use gpui_kit::assets::IconName;
    let theme = cx.theme();
    let mark = |id: &'static str, icon: IconName, present: bool, tooltip: &'static str| {
        div()
            .id((id, row_ix))
            .flex_shrink_0()
            .child(
                Icon::new(icon)
                    .small()
                    .text_color(if present { theme.primary } else { theme.muted_foreground })
                    .when(!present, |icon| icon.opacity(0.35)),
            )
            .tooltip(move |window, cx| Tooltip::new(tooltip).build(window, cx))
    };
    let device_tip = match (marks.device, marks.deleted_on_device) {
        (true, _) => "端末にあります",
        (false, true) => "端末から削除しました。開くと端末に戻せます",
        (false, false) => "端末にありません。次の同期で端末に保存します",
    };
    let (cloud_icon, cloud_tip) = match (marks.cloud, marks.deleted_on_device) {
        (true, true) => (IconName::Archive, "クラウドに保管しています"),
        (true, false) => (IconName::Cloud, "クラウドにあります"),
        (false, _) => (IconName::CloudOff, "クラウドにありません。次の同期でクラウドに保存します"),
    };
    h_flex().flex_shrink_0().gap_1().child(mark("on-device", IconName::Tablet, marks.device, device_tip)).child(mark(
        "on-cloud",
        cloud_icon,
        marks.cloud,
        cloud_tip,
    ))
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
        (report.moved, "クラウドで名前を変更・移動"),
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
    keep_revisions: Entity<bool>,
    folder: Entity<InputState>,
    linked: Entity<bool>,
}

impl SyncForm {
    fn new(settings: &SyncSettings, window: &mut Window, cx: &mut Context<QuadernoApp>) -> Self {
        let folder = settings.google_drive.folder.clone();
        let folder = cx.new(|cx| InputState::new(window, cx).placeholder(DEFAULT_FOLDER).default_value(folder));
        Self {
            enabled: cx.new(|_| settings.enabled),
            sync_on_connect: cx.new(|_| settings.sync_on_connect),
            keep_revisions: cx.new(|_| settings.google_drive.keep_revisions),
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
            let available = OAuthClient::built_in().is_some();
            let button = if linked {
                Button::new("google-unlink").label("連携を解除").small().ghost().on_click(move |_, window, cx| {
                    view.update(cx, |this, cx| this.unlink_google_account(&form, window, cx))
                })
            } else {
                Button::new("google-link")
                    .label("Google アカウントと連携")
                    .small()
                    .outline()
                    .disabled(!available)
                    .on_click(move |_, window, cx| {
                        view.update(cx, |this, cx| this.link_google_account(&form, window, cx))
                    })
            };
            h_flex()
                .gap_2()
                .child(div().text_sm().child(if linked { "連携済み" } else { "連携していません" }))
                .child(button)
        };
        let note = v_flex()
            .gap_1()
            .text_xs()
            .text_color(muted)
            .when(OAuthClient::built_in().is_none(), |el| el.child(NO_BUILT_IN_CLIENT))
            .child(
                "このアプリが Google Drive に保存したファイルだけを同期します。Drive の画面やほかのアプリで入れた \
                 PDF は、サイドバーの「Drive から取り込む」で選ぶと、同期先フォルダにコピーして同期します。",
            )
            .child(
                "Google Drive を端末の保管庫として使います。端末で削除したファイルは Drive に残り、ファイル一覧で\
                 開くと端末に戻せます。Drive で削除したファイルも端末には残ります。端末で名前を変えたり移動したり\
                 したファイルは、Drive でも同じようにします。ファイル一覧のスイッチで、項目ごとに同期するかを切り\
                 替えられます。",
            );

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
                    .child(field().label("Google アカウント").child(account))
                    .child(
                        field()
                            .label("同期先フォルダ")
                            .description(
                                "Google Drive のマイドライブからのパス。このアプリが作ったフォルダを使い、なければ作成します",
                            )
                            .child(Input::new(&self.folder)),
                    )
                    .child(
                        field().label("自動で同期").child(
                            h_flex()
                                .gap_2()
                                .child(switch("sync-on-connect", &self.sync_on_connect))
                                .child(div().text_sm().child("端末に接続するたびに同期する")),
                        ),
                    )
                    .child(
                        field()
                            .label("変更前の版")
                            .description(
                                "端末で書き込みをしたファイルなどを上書きする前の版を、期限なしで Drive に残します。\
                                 Drive の容量を使います。オフでも、Drive は古い版を 30 日間残します",
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(switch("keep-revisions", &self.keep_revisions))
                                    .child(div().text_sm().child("変更前の版を期限なしで残す")),
                            ),
                    ),
            )
            .child(note)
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
