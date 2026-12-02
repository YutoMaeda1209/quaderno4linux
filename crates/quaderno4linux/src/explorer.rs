//! ファイルエクスプローラー: 閲覧、転送、ファイル操作。

use std::path::PathBuf;
use std::sync::Arc;

use gpui_kit::component::breadcrumb::{Breadcrumb, BreadcrumbItem};
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::empty::{Empty, EmptyDescription, EmptyHeader, EmptyMedia, EmptyMediaVariant, EmptyTitle};
use gpui_kit::component::separator::Separator;
use gpui_kit::component::table::{Column, DataTable, TableDelegate, TableState};
use gpui_kit::component::toolbar::Toolbar;
use gpui_kit::component::{ActiveTheme, Disableable, Icon, IconName, Sizable, h_flex, v_flex};
use gpui_kit::{
    App, ClickEvent, Context, Div, Entity, ExternalPaths, PathPromptOptions, SharedString, Stateful, WeakEntity,
    Window, div, prelude::*, px,
};
use quaderno_core::{DeviceClient, Entry, format_date, format_size};

use crate::app::actions::*;
use crate::app::{Clipboard, ClipboardMode, Connection, QuadernoApp, device_status, is_double_click};
use crate::cloud::{SyncMarks, sync_marks};
use crate::tasks::TaskProgress;

impl QuadernoApp {
    /// 端末の現在のフォルダの項目を一覧に表示する。同期がオンなら、クラウドにだけある項目も作り直す。
    pub fn set_entries(&mut self, mut entries: Vec<Entry>) {
        entries.sort_by(|a, b| {
            b.is_folder()
                .cmp(&a.is_folder())
                .then_with(|| a.entry_name.to_lowercase().cmp(&b.entry_name.to_lowercase()))
        });
        self.selection.retain(|id| entries.iter().any(|e| &e.entry_id == id));
        self.entries = entries;
        self.cursor = self.cursor.filter(|&c| c < self.entries.len());
        self.anchor = self.anchor.filter(|&c| c < self.entries.len());
        self.update_cloud_only();
    }

    /// 接続中で、ほかの処理を実行していなければ `true`。
    fn can_operate(&self) -> bool {
        self.client().is_some() && self.busy.is_none()
    }

    pub fn selected_entries(&self) -> Vec<Entry> {
        self.entries.iter().filter(|e| self.selection.contains(&e.entry_id)).cloned().collect()
    }

    pub fn require_client(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<Arc<DeviceClient>> {
        let client = self.client();
        if client.is_none() {
            self.notify_warning("端末に接続していません", window, cx);
        }
        client
    }

    /// 現在のフォルダを読み込み直す。
    pub fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(client) = self.require_client(window, cx) else { return };
        let folder = self.current_folder();
        self.run_task(
            "読み込んでいます",
            window,
            cx,
            move |_| {
                let entries = client.list_folder(&folder)?;
                let status = device_status(&client);
                Ok((entries, status))
            },
            |this, result, window, cx| match result {
                Ok((entries, new_status)) => {
                    this.set_entries(entries);
                    if let Connection::Connected { status, .. } = &mut this.connection {
                        *status = new_status;
                    }
                }
                Err(e) => this.notify_error("フォルダを読み込めません", &e, window, cx),
            },
        );
    }

    /// `path` (ルートから始まるフォルダの列) の最後のフォルダに移動する。
    fn navigate(&mut self, path: Vec<(String, String)>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(client) = self.require_client(window, cx) else { return };
        let folder = path.last().map(|p| p.0.clone()).unwrap_or_default();
        self.run_task(
            "読み込んでいます",
            window,
            cx,
            move |_| Ok(client.list_folder(&folder)?),
            move |this, result, window, cx| match result {
                Ok(entries) => {
                    this.path = path;
                    this.selection.clear();
                    this.cursor = None;
                    this.anchor = None;
                    this.set_entries(entries);
                    if !this.entries.is_empty() {
                        this.table.update(cx, |table, cx| table.scroll_to_row(0, cx));
                    }
                }
                Err(e) => this.notify_error("フォルダを開けません", &e, window, cx),
            },
        );
    }

    fn open_entry(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(entry) = self.entries.get(ix).cloned() else {
            // 端末の項目のあとの行は、クラウドにだけある項目。
            if let Some(item) = self.cloud_only.get(ix - self.entries.len()) {
                let message = format!("「{}」はクラウドにだけあります。同期すると端末に保存されます", item.name);
                self.notify_warning(message, window, cx);
            }
            return;
        };
        if entry.is_folder() {
            let mut path = self.path.clone();
            path.push((entry.entry_id, entry.entry_name));
            self.navigate(path, window, cx);
        } else {
            self.selection = [entry.entry_id.clone()].into();
            self.open_document(entry, window, cx);
        }
    }

    /// 文書を一時ディレクトリにダウンロードし、既定のアプリ (PDF ビューアー) で開く。
    fn open_document(&mut self, entry: Entry, window: &mut Window, cx: &mut Context<Self>) {
        let Some(client) = self.require_client(window, cx) else { return };
        // 同名の文書が別のフォルダにあっても衝突しないよう、文書 ID ごとにディレクトリを分ける。
        let dir = std::env::temp_dir().join("quaderno4linux").join(&entry.entry_id);
        self.run_task(
            "ダウンロードしています",
            window,
            cx,
            move |progress| {
                progress.set_detail(entry.entry_name.clone());
                std::fs::create_dir_all(&dir)?;
                Ok(client.download_entry(&entry, &dir, &progress.callback())?)
            },
            |this, result, window, cx| match result {
                Ok(path) => cx.open_with_system(&path),
                Err(e) => this.notify_error("文書を開けません", &e, window, cx),
            },
        );
    }

    fn go_up(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.path.len() > 1 {
            let mut path = self.path.clone();
            path.pop();
            self.navigate(path, window, cx);
        }
    }

    // ----- 選択 ---------------------------------------------------------

    pub fn click_row(&mut self, ix: usize, ev: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus_handle, cx);
        if is_double_click(ev) {
            self.open_entry(ix, window, cx);
            return;
        }
        let Some(entry) = self.entries.get(ix) else { return };
        let id = entry.entry_id.clone();
        let mods = ev.modifiers();
        if mods.shift {
            let anchor = self.anchor.unwrap_or(ix);
            let (a, b) = if anchor <= ix { (anchor, ix) } else { (ix, anchor) };
            if !mods.control {
                self.selection.clear();
            }
            for e in &self.entries[a..=b] {
                self.selection.insert(e.entry_id.clone());
            }
        } else if mods.control {
            if !self.selection.remove(&id) {
                self.selection.insert(id);
            }
            self.anchor = Some(ix);
        } else {
            self.selection = [id].into();
            self.anchor = Some(ix);
        }
        self.cursor = Some(ix);
        cx.notify();
    }

    fn move_cursor(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.entries.is_empty() {
            return;
        }
        let max = self.entries.len() as isize - 1;
        let ix = match self.cursor {
            Some(c) => (c as isize + delta).clamp(0, max) as usize,
            None => 0,
        };
        self.cursor = Some(ix);
        self.anchor = Some(ix);
        self.selection = [self.entries[ix].entry_id.clone()].into();
        self.table.update(cx, |table, cx| table.scroll_to_row(ix, cx));
        cx.notify();
    }

    // ----- 操作 ---------------------------------------------------------

    /// 現在のフォルダの中身を変える処理 `work` をバックグラウンドで実行し、フォルダを読み込み直して
    /// から `done` を呼ぶ。失敗したときは途中まで反映されている可能性があるので、エラーを通知してフォ
    /// ルダを読み込み直す。
    fn modify_folder<R: Send + 'static>(
        &mut self,
        label: &'static str,
        error_summary: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
        work: impl FnOnce(&DeviceClient, &str, &TaskProgress) -> anyhow::Result<R> + Send + 'static,
        done: impl FnOnce(&mut Self, R, &mut Window, &mut Context<Self>) + 'static,
    ) {
        let Some(client) = self.require_client(window, cx) else { return };
        let folder = self.current_folder();
        self.run_task(
            label,
            window,
            cx,
            move |progress| {
                let output = work(&client, &folder, &progress)?;
                Ok((output, client.list_folder(&folder)?))
            },
            move |this, result, window, cx| match result {
                Ok((output, entries)) => {
                    this.set_entries(entries);
                    done(this, output, window, cx);
                }
                Err(e) => {
                    this.notify_error(error_summary, &e, window, cx);
                    this.refresh(window, cx);
                }
            },
        );
    }

    pub fn new_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.require_client(window, cx).is_none() {
            return;
        }
        self.prompt_text(
            "新しいフォルダ",
            "フォルダ名を入力してください",
            "新しいフォルダ",
            "作成",
            window,
            cx,
            |this, name, window, cx| {
                this.modify_folder(
                    "フォルダを作成しています",
                    "フォルダを作成できません",
                    window,
                    cx,
                    move |client, parent, _| {
                        client.create_folder(parent, &name)?;
                        Ok(name)
                    },
                    |this, name, window, cx| {
                        if let Some(e) = this.entries.iter().find(|e| e.entry_name == name) {
                            this.selection = [e.entry_id.clone()].into();
                        }
                        this.notify_success(format!("フォルダ「{name}」を作成しました"), window, cx);
                    },
                );
            },
        );
    }

    pub fn rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let selected = self.selected_entries();
        let [entry] = selected.as_slice() else {
            self.notify_warning("名前を変更する項目を 1 つ選択してください", window, cx);
            return;
        };
        let entry = entry.clone();
        let current = entry.entry_name.clone();
        self.prompt_text(
            "名前の変更",
            format!("「{current}」の新しい名前"),
            current.clone(),
            "変更",
            window,
            cx,
            move |this, name, window, cx| {
                if name == current {
                    return;
                }
                let entry = entry.clone();
                this.modify_folder(
                    "名前を変更しています",
                    "名前を変更できません",
                    window,
                    cx,
                    move |client, _, _| {
                        client.rename(&entry, &name)?;
                        Ok(name)
                    },
                    |this, name, window, cx| {
                        this.notify_success(format!("「{name}」に名前を変更しました"), window, cx);
                    },
                );
            },
        );
    }

    pub fn delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let selected = self.selected_entries();
        let message = match selected.as_slice() {
            [] => {
                self.notify_warning("削除する項目を選択してください", window, cx);
                return;
            }
            [e] if e.is_folder() => {
                format!("フォルダ「{}」とその中身をすべて削除します。元に戻せません。", e.entry_name)
            }
            [e] => format!("「{}」を削除します。元に戻せません。", e.entry_name),
            _ => format!("{} 件の項目を削除します。フォルダは中身ごと削除されます。元に戻せません。", selected.len()),
        };
        self.confirm("削除の確認", message, "削除", true, window, cx, move |this, window, cx| {
            let entries = selected.clone();
            this.modify_folder(
                "削除しています",
                "削除できません",
                window,
                cx,
                move |client, _, progress| {
                    for e in &entries {
                        progress.set_detail(e.entry_name.clone());
                        client.delete(e)?;
                    }
                    Ok(entries.len())
                },
                |this, n, window, cx| this.notify_success(format!("{n} 件を削除しました"), window, cx),
            );
        });
    }

    fn set_clipboard(&mut self, mode: ClipboardMode, window: &mut Window, cx: &mut Context<Self>) {
        let entries = self.selected_entries();
        if entries.is_empty() {
            self.notify_warning("項目を選択してください", window, cx);
            return;
        }
        self.push_log(format!(
            "{} 件を{}しました。移動先のフォルダで「貼り付け」を押してください",
            entries.len(),
            mode.label()
        ));
        self.clipboard = Some(Clipboard { mode, entries, source_folder: self.current_folder() });
        cx.notify();
    }

    pub fn paste(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.require_client(window, cx).is_none() {
            return;
        }
        let Some(clip) = self.clipboard.as_ref() else {
            self.notify_warning("クリップボードが空です", window, cx);
            return;
        };
        // フォルダを自分自身やその子孫にコピー・移動してはいけない。
        let ancestors: Vec<&str> = self.path.iter().map(|p| p.0.as_str()).collect();
        if let Some(bad) = clip.entries.iter().find(|e| e.is_folder() && ancestors.contains(&e.entry_id.as_str())) {
            let msg = format!("フォルダ「{}」をそれ自身の中に貼り付けることはできません", bad.entry_name);
            self.notify_warning(msg, window, cx);
            return;
        }
        let mode = clip.mode;
        if mode == ClipboardMode::Cut && clip.source_folder == self.current_folder() {
            self.clipboard = None;
            cx.notify();
            return;
        }
        let entries = clip.entries.clone();
        let mut names: Vec<String> = self.entries.iter().map(|e| e.entry_name.clone()).collect();
        let (label, verb) = match mode {
            ClipboardMode::Copy => ("コピーしています", "コピー"),
            ClipboardMode::Cut => ("移動しています", "移動"),
        };
        self.modify_folder(
            label,
            "貼り付けに失敗しました",
            window,
            cx,
            move |client, dest, progress| {
                for e in &entries {
                    progress.set_detail(e.entry_name.clone());
                    match mode {
                        ClipboardMode::Copy => {
                            let name = unique_name(&e.entry_name, &names, e.is_folder());
                            client.copy_to(e, dest, Some(&name))?;
                            names.push(name);
                        }
                        ClipboardMode::Cut => client.move_to(e, dest)?,
                    }
                }
                Ok(entries.len())
            },
            move |this, n, window, cx| {
                if mode == ClipboardMode::Cut {
                    this.clipboard = None;
                }
                this.notify_success(format!("{n} 件を{verb}しました"), window, cx);
            },
        );
    }

    /// ローカルのファイル (またはフォルダ) を選んでもらい、現在のフォルダにアップロードする。
    pub fn upload(&mut self, directories: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.require_client(window, cx).is_none() {
            return;
        }
        let options = PathPromptOptions {
            files: !directories,
            directories,
            multiple: true,
            prompt: Some(if directories { "フォルダをアップロード" } else { "アップロード" }.into()),
        };
        self.prompt_for_paths(options, window, cx, |this, paths, window, cx| this.upload_paths(paths, window, cx));
    }

    pub fn upload_paths(&mut self, paths: Vec<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        if self.require_client(window, cx).is_none() || paths.is_empty() {
            return;
        }
        let non_pdf = paths
            .iter()
            .filter(|p| p.is_file() && !p.extension().is_some_and(|e| e.eq_ignore_ascii_case("pdf")))
            .count();
        if non_pdf > 0 {
            self.notify_warning(
                format!("PDF 以外のファイルが {non_pdf} 件含まれています。端末で開けない可能性があります"),
                window,
                cx,
            );
        }
        self.modify_folder(
            "アップロードしています",
            "アップロードに失敗しました",
            window,
            cx,
            move |client, dest, progress| {
                let cb = progress.callback();
                for p in &paths {
                    progress.set_detail(p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
                    if p.is_dir() {
                        client.upload_dir(p, dest, &cb)?;
                    } else {
                        client.upload_file(p, dest, &cb)?;
                    }
                }
                Ok(paths.len())
            },
            |this, n, window, cx| this.notify_success(format!("{n} 件をアップロードしました"), window, cx),
        );
    }

    /// ローカルのディレクトリを選んでもらい、選択中の項目をそこにダウンロードする。
    pub fn download(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.require_client(window, cx).is_none() {
            return;
        }
        let entries = self.selected_entries();
        if entries.is_empty() {
            self.notify_warning("ダウンロードする項目を選択してください", window, cx);
            return;
        }
        let options =
            PathPromptOptions {
                files: false, directories: true, multiple: false, prompt: Some("ここに保存".into())
            };
        self.prompt_for_paths(options, window, cx, |this, mut dirs, window, cx| {
            if let Some(dir) = dirs.pop() {
                this.download_to(entries, dir, window, cx);
            }
        });
    }

    /// ファイル選択ダイアログを開き、ユーザーがパスを選んだら `on_paths` を呼ぶ。
    fn prompt_for_paths(
        &mut self,
        options: PathPromptOptions,
        window: &mut Window,
        cx: &mut Context<Self>,
        on_paths: impl FnOnce(&mut Self, Vec<PathBuf>, &mut Window, &mut Context<Self>) + 'static,
    ) {
        let rx = cx.prompt_for_paths(options);
        cx.spawn_in(window, async move |this, cx| {
            let result = rx.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(Ok(Some(paths))) => on_paths(this, paths, window, cx),
                Ok(Err(e)) => this.notify_error(
                    "ファイル選択ダイアログを開けません",
                    format!(
                        "{e:#} (xdg-desktop-portal の GNOME/KDE/GTK 実装が必要です。\
                         ファイルをウィンドウにドラッグ＆ドロップしてアップロードすることもできます)"
                    ),
                    window,
                    cx,
                ),
                _ => {}
            });
        })
        .detach();
    }

    fn download_to(&mut self, entries: Vec<Entry>, dir: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let Some(client) = self.require_client(window, cx) else { return };
        self.run_task(
            "ダウンロードしています",
            window,
            cx,
            move |progress| {
                let cb = progress.callback();
                for e in &entries {
                    progress.set_detail(e.entry_name.clone());
                    client.download_entry(e, &dir, &cb)?;
                }
                Ok((entries.len(), dir))
            },
            |this, result, window, cx| match result {
                Ok((n, dir)) => {
                    this.notify_success(format!("{n} 件を {} にダウンロードしました", dir.display()), window, cx)
                }
                Err(e) => this.notify_error("ダウンロードに失敗しました", &e, window, cx),
            },
        );
    }

    // ----- アクションハンドラ -------------------------------------------

    pub fn on_refresh(&mut self, _: &Refresh, window: &mut Window, cx: &mut Context<Self>) {
        self.refresh(window, cx);
    }
    pub fn on_go_up(&mut self, _: &GoUp, window: &mut Window, cx: &mut Context<Self>) {
        self.go_up(window, cx);
    }
    pub fn on_open_selected(&mut self, _: &OpenSelected, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(ix) = self.cursor {
            self.open_entry(ix, window, cx);
        }
    }
    pub fn on_delete_selected(&mut self, _: &DeleteSelected, window: &mut Window, cx: &mut Context<Self>) {
        self.delete(window, cx);
    }
    pub fn on_rename_selected(&mut self, _: &RenameSelected, window: &mut Window, cx: &mut Context<Self>) {
        self.rename(window, cx);
    }
    pub fn on_copy_selected(&mut self, _: &CopySelected, window: &mut Window, cx: &mut Context<Self>) {
        self.set_clipboard(ClipboardMode::Copy, window, cx);
    }
    pub fn on_cut_selected(&mut self, _: &CutSelected, window: &mut Window, cx: &mut Context<Self>) {
        self.set_clipboard(ClipboardMode::Cut, window, cx);
    }
    pub fn on_paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        self.paste(window, cx);
    }
    pub fn on_select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        self.selection = self.entries.iter().map(|e| e.entry_id.clone()).collect();
        cx.notify();
    }
    pub fn on_select_prev(&mut self, _: &SelectPrev, _: &mut Window, cx: &mut Context<Self>) {
        self.move_cursor(-1, cx);
    }
    pub fn on_select_next(&mut self, _: &SelectNext, _: &mut Window, cx: &mut Context<Self>) {
        self.move_cursor(1, cx);
    }
    pub fn on_clear_selection(&mut self, _: &ClearSelection, _: &mut Window, cx: &mut Context<Self>) {
        self.selection.clear();
        cx.notify();
    }
    pub fn on_new_folder(&mut self, _: &NewFolder, window: &mut Window, cx: &mut Context<Self>) {
        self.new_folder(window, cx);
    }
    pub fn on_upload(&mut self, _: &Upload, window: &mut Window, cx: &mut Context<Self>) {
        self.upload(false, window, cx);
    }
    pub fn on_download(&mut self, _: &Download, window: &mut Window, cx: &mut Context<Self>) {
        self.download(window, cx);
    }

    // ----- 描画 ---------------------------------------------------------

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let enabled = self.can_operate();
        let has_sel = !self.selection.is_empty();
        let one_sel = self.selection.len() == 1;
        let can_paste = self.clipboard.is_some();

        let btn = |id: &'static str, label: &'static str, icon: IconName, tip: &'static str| {
            Button::new(id).label(label).icon(icon).ghost().tooltip(tip)
        };

        let toolbar = Toolbar::new("explorer-toolbar")
            .small()
            .flex_wrap()
            .child(
                btn("up", "上へ", IconName::ArrowUp, "親フォルダへ (Backspace)")
                    .disabled(!enabled || self.path.len() <= 1)
                    .on_click(cx.listener(|this, _, window, cx| this.go_up(window, cx))),
            )
            .child(
                btn("refresh", "更新", IconName::Redo, "再読み込み (F5)")
                    .disabled(!enabled)
                    .on_click(cx.listener(|this, _, window, cx| this.refresh(window, cx))),
            )
            .content(Separator::vertical().h(px(18.)).mx_1())
            .child(
                btn("upload", "アップロード", IconName::ArrowUp, "ファイルをアップロード (Ctrl+U)")
                    .disabled(!enabled)
                    .on_click(cx.listener(|this, _, window, cx| this.upload(false, window, cx))),
            )
            .child(
                btn("upload-dir", "フォルダをアップロード", IconName::FolderOpen, "フォルダごとアップロード")
                    .disabled(!enabled)
                    .on_click(cx.listener(|this, _, window, cx| this.upload(true, window, cx))),
            )
            .child(
                btn("download", "ダウンロード", IconName::ArrowDown, "選択項目をダウンロード (Ctrl+D)")
                    .disabled(!enabled || !has_sel)
                    .on_click(cx.listener(|this, _, window, cx| this.download(window, cx))),
            )
            .content(Separator::vertical().h(px(18.)).mx_1())
            .child(
                btn("new-folder", "新しいフォルダ", IconName::Plus, "フォルダを作成 (Ctrl+Shift+N)")
                    .disabled(!enabled)
                    .on_click(cx.listener(|this, _, window, cx| this.new_folder(window, cx))),
            )
            .child(
                btn("copy", "コピー", IconName::Copy, "コピー (Ctrl+C)")
                    .disabled(!enabled || !has_sel)
                    .on_click(cx.listener(|this, _, window, cx| this.set_clipboard(ClipboardMode::Copy, window, cx))),
            )
            .child(
                btn("cut", "切り取り", IconName::Replace, "移動のため切り取り (Ctrl+X)")
                    .disabled(!enabled || !has_sel)
                    .on_click(cx.listener(|this, _, window, cx| this.set_clipboard(ClipboardMode::Cut, window, cx))),
            )
            .child(
                btn("paste", "貼り付け", IconName::Inbox, "このフォルダに貼り付け (Ctrl+V)")
                    .disabled(!enabled || !can_paste)
                    .on_click(cx.listener(|this, _, window, cx| this.paste(window, cx))),
            )
            .child(
                btn("rename", "名前の変更", IconName::ALargeSmall, "名前を変更 (F2)")
                    .disabled(!enabled || !one_sel)
                    .on_click(cx.listener(|this, _, window, cx| this.rename(window, cx))),
            )
            .child(
                btn("delete", "削除", IconName::Delete, "削除 (Delete)")
                    .disabled(!enabled || !has_sel)
                    .on_click(cx.listener(|this, _, window, cx| this.delete(window, cx))),
            );

        div().px_2().py_1().border_b_1().border_color(cx.theme().border).child(toolbar)
    }

    fn render_breadcrumb(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let enabled = self.can_operate();
        let items = self.path.iter().enumerate().map(|(depth, (_, name))| {
            let last = depth + 1 == self.path.len();
            BreadcrumbItem::new(SharedString::from(name.clone())).disabled(!enabled || last).on_click(cx.listener(
                move |this, _, window, cx| {
                    let path = this.path[..=depth].to_vec();
                    this.navigate(path, window, cx);
                },
            ))
        });
        h_flex().px_3().py_2().child(Breadcrumb::new().children(items))
    }

    pub fn render_explorer(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme().clone();

        let body = if self.client().is_none() {
            empty_state(
                Some(IconName::BookOpen),
                "端末に接続してください",
                "USB は「USB で接続」、Bluetooth はペアリング済み端末の「接続」、Wi-Fi は「端末を検索」から接続します",
            )
            .into_any_element()
        } else {
            DataTable::new(&self.table).bordered(false).stripe(true).into_any_element()
        };

        v_flex()
            .id("explorer")
            .flex_1()
            .min_w_0()
            .h_full()
            .child(self.render_toolbar(cx))
            .child(self.render_breadcrumb(cx))
            .child(
                // 表は自身の背景で塗られるため、ドロップ先の強調は半透明の層を上に重ねて表示する。
                // 層はマウス操作を遮らない。
                v_flex().flex_1().min_h_0().relative().child(body).child(
                    div()
                        .id("drop-target")
                        .absolute()
                        .inset_0()
                        .drag_over::<ExternalPaths>(move |style, _, _, _| style.bg(theme.drop_target)),
                ),
            )
            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                this.upload_paths(paths.paths().to_vec(), window, cx);
            }))
    }
}

fn empty_state(icon: Option<IconName>, title: &'static str, description: &'static str) -> Empty {
    let header = EmptyHeader::new()
        .title(EmptyTitle::new().child(title))
        .description(EmptyDescription::new().child(description));
    let header = match icon {
        Some(icon) => header.media(EmptyMedia::new().with_variant(EmptyMediaVariant::Icon).child(Icon::new(icon))),
        None => header,
    };
    Empty::new().size_full().header(header)
}

/// ファイル一覧の行。項目と選択状態は [`QuadernoApp`] が持ち、ここでは読み取るだけにする。そうする
/// ことで、表がアプリ独自の複数選択に対応できる。
pub struct EntryTable {
    app: WeakEntity<QuadernoApp>,
}

impl EntryTable {
    pub fn new(app: WeakEntity<QuadernoApp>) -> Self {
        Self { app }
    }
}

impl TableDelegate for EntryTable {
    fn columns_count(&self, _: &App) -> usize {
        4
    }

    fn rows_count(&self, cx: &App) -> usize {
        self.app.upgrade().map_or(0, |app| {
            let this = app.read(cx);
            this.entries.len() + this.cloud_only.len()
        })
    }

    fn column(&self, col_ix: usize, _: &App) -> Column {
        match col_ix {
            0 => Column::new("name", "名前").width(px(380.)).min_width(px(120.)),
            1 => Column::new("size", "サイズ").width(px(90.)).text_right(),
            2 => Column::new("pages", "ページ").width(px(70.)).text_right(),
            _ => Column::new("modified", "更新日時").width(px(150.)),
        }
    }

    fn render_tr(&mut self, row_ix: usize, _: &mut Window, cx: &mut Context<TableState<Self>>) -> Stateful<Div> {
        let row = div().id(("entry", row_ix));
        let Some(app) = self.app.upgrade() else { return row };
        let (selected, dimmed) = {
            let this = app.read(cx);
            match this.entries.get(row_ix) {
                Some(e) => (
                    this.selection.contains(&e.entry_id),
                    this.clipboard.as_ref().is_some_and(|c| {
                        c.mode == ClipboardMode::Cut && c.entries.iter().any(|x| x.entry_id == e.entry_id)
                    }),
                ),
                // クラウドにだけある項目は、端末にないことがわかるよう薄く表示する。
                None => (false, true),
            }
        };
        row.when(selected, |el| el.bg(cx.theme().table_active))
            .when(dimmed, |el| el.opacity(0.5))
            .on_click(move |ev, window, cx| app.update(cx, |this, cx| this.click_row(row_ix, ev, window, cx)))
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let Some(app) = self.app.upgrade() else { return div().into_any_element() };
        let this = app.read(cx);
        let Some(e) = this.entries.get(row_ix).cloned() else {
            let item = this.cloud_only.get(row_ix - this.entries.len()).cloned();
            return match (col_ix, item) {
                (0, Some(item)) => {
                    let marks = this.sync_marks(&item.name, false);
                    name_cell(row_ix, &item.name, item.is_folder, marks, &app, cx).into_any_element()
                }
                _ => div().into_any_element(),
            };
        };
        let marks = this.sync_marks(&e.entry_name, true);
        let muted = cx.theme().muted_foreground;
        match col_ix {
            0 => name_cell(row_ix, &e.entry_name, e.is_folder(), marks, &app, cx).into_any_element(),
            1 => div().text_color(muted).child(e.file_size.map(format_size).unwrap_or_default()).into_any_element(),
            2 => div()
                .text_color(muted)
                .child(e.total_page.map(|p| p.to_string()).unwrap_or_default())
                .into_any_element(),
            _ => div()
                .text_color(muted)
                .child(e.modified_date.as_deref().or(e.created_date.as_deref()).map(format_date).unwrap_or_default())
                .into_any_element(),
        }
    }

    fn cell_label(&self, row_ix: usize, col_ix: usize, cx: &App) -> Option<SharedString> {
        let app = self.app.upgrade()?;
        let this = app.read(cx);
        let name = match this.entries.get(row_ix) {
            Some(e) => &e.entry_name,
            None => &this.cloud_only.get(row_ix - this.entries.len())?.name,
        };
        match col_ix {
            0 => Some(name.clone().into()),
            _ => None,
        }
    }

    fn render_empty(&mut self, _: &mut Window, _: &mut Context<TableState<Self>>) -> impl IntoElement {
        empty_state(Some(IconName::Inbox), "このフォルダは空です", "ファイルをドロップしてアップロードできます")
    }
}

/// 名前の列。同期がオンなら、同期の状態のマークとスイッチも表示する。
fn name_cell(
    row_ix: usize,
    name: &str,
    is_folder: bool,
    marks: Option<SyncMarks>,
    app: &Entity<QuadernoApp>,
    cx: &App,
) -> impl IntoElement {
    let muted = cx.theme().muted_foreground;
    let (icon, color) = if is_folder { (IconName::Folder, cx.theme().primary) } else { (IconName::File, muted) };
    h_flex()
        .min_w_0()
        .gap_2()
        .child(Icon::new(icon).small().text_color(color))
        .child(div().truncate().child(name.to_string()))
        .when_some(marks, |el, marks| el.child(sync_marks(row_ix, name, marks, app.clone(), cx)))
}

/// `name` を返す。すでに使われていれば `name (コピー)`、`name (コピー 2)` … を返す (拡張子は保つ)。
pub fn unique_name(name: &str, existing: &[String], is_folder: bool) -> String {
    if !existing.iter().any(|n| n == name) {
        return name.to_string();
    }
    let (stem, ext) = match name.rfind('.') {
        Some(i) if !is_folder && i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    (1..)
        .map(|n| if n == 1 { format!("{stem} (コピー){ext}") } else { format!("{stem} (コピー {n}){ext}") })
        .find(|candidate| !existing.iter().any(|e| e == candidate))
        .expect("an unused name exists")
}

#[cfg(test)]
mod tests {
    use super::unique_name;

    #[test]
    fn unique_names() {
        let existing = vec!["a.pdf".to_string(), "a (コピー).pdf".to_string(), "dir.x".to_string()];
        assert_eq!(unique_name("b.pdf", &existing, false), "b.pdf");
        assert_eq!(unique_name("a.pdf", &existing, false), "a (コピー 2).pdf");
        assert_eq!(unique_name("dir.x", &existing, true), "dir.x (コピー)");
    }
}
