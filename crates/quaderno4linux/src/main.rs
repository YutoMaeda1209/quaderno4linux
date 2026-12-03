//! Quaderno4Linux: 富士通 Quaderno のデスクトップ管理アプリ。

mod app;
mod cloud;
mod dialogs;
mod explorer;
mod mcp;
mod settings;
mod tasks;
mod update;

use std::borrow::Cow;
use std::fs::File;
use std::io::Write;
use std::path::PathBuf;

use gpui_kit::component::{Theme, TitleBar};
use gpui_kit::{
    Anchor, App, AppContext, AssetSource, Bounds, KeyBinding, SharedString, WindowBounds, WindowOptions, px, size,
};

use crate::app::QuadernoApp;

fn main() {
    // `quaderno4linux --connect <address>` で起動するとすぐに接続する (quaderno-mock と組み合わせる
    // と便利)。
    let args: Vec<String> = std::env::args().collect();
    let initial_address = args.iter().position(|a| a == "--connect").and_then(|i| args.get(i + 1).cloned());

    if args.get(1).is_some_and(|a| a == "mcp") {
        init_logging("mcp.log");
        if let Err(e) = mcp::run(initial_address) {
            log::error!("MCP サーバーが異常終了しました: {e:#}");
            std::process::exit(1);
        }
        return;
    }
    init_logging(LOG_FILE);

    gpui_kit::application().with_assets(AppAssets).run(move |cx: &mut App| {
        gpui_kit::init(cx);
        Theme::update(cx, |theme| {
            theme.notification.placement = Anchor::BottomRight;
            // 通知をステータスバーより上に表示する。
            theme.notification.margins.bottom = px(42.);
        });
        bind_keys(cx);
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();

        let bounds = Bounds::centered(None, size(px(1100.), px(720.)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitleBar::title_bar_options()),
            window_min_size: Some(size(px(720.), px(480.))),
            app_id: Some("io.github.yutomaeda1209.quaderno4linux".into()),
            ..Default::default()
        };
        gpui_kit::open_window(options, cx, |window, cx| {
            window.set_window_title("Quaderno4Linux");
            cx.new(|cx| QuadernoApp::new(initial_address.clone(), window, cx))
        })
        .expect("failed to open the main window");
        cx.activate(true);
    });
}

// GPUI Component が使うアイコンのほかに、ファイル一覧の同期のマークに使うアイコンを埋め込む。
gpui_kit::assets::icon_assets!(ExtraIcons, [Tablet, Cloud, CloudOff, CloudDownload, Archive]);

struct AppAssets;

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> gpui_kit::Result<Option<Cow<'static, [u8]>>> {
        if let Ok(Some(data)) = gpui_kit::assets::Assets.load(path) {
            return Ok(Some(data));
        }
        ExtraIcons.load(path)
    }

    fn list(&self, path: &str) -> gpui_kit::Result<Vec<SharedString>> {
        let mut paths = gpui_kit::assets::Assets.list(path)?;
        paths.extend(ExtraIcons.list(path)?);
        Ok(paths)
    }
}

const LOG_FILE: &str = "quaderno4linux.log";

/// `~/.local/state/quaderno4linux/quaderno4linux.log`。起動のたびに上書きする。
pub fn log_file_path() -> Option<PathBuf> {
    state_file(LOG_FILE)
}

fn state_file(name: &str) -> Option<PathBuf> {
    Some(dirs::state_dir()?.join("quaderno4linux").join(name))
}

/// 標準エラー出力と、作成できればログファイルにログを出力する。MCP サーバーはアプリと同時に動くので、
/// アプリのログを上書きしないよう別のファイル (`mcp.log`) に出す。
fn init_logging(file_name: &str) {
    let file = state_file(file_name).and_then(|path| {
        std::fs::create_dir_all(path.parent()?).ok()?;
        File::create(path).ok()
    });
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .target(env_logger::Target::Pipe(Box::new(Tee(file))))
        .init();
}

struct Tee(Option<File>);

impl Write for Tee {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if let Some(f) = &mut self.0 {
            let _ = f.write_all(buf);
        }
        std::io::stderr().write_all(buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if let Some(f) = &mut self.0 {
            let _ = f.flush();
        }
        std::io::stderr().flush()
    }
}

fn bind_keys(cx: &mut App) {
    use crate::app::actions::*;
    let ctx = Some(app::CONTEXT);
    cx.bind_keys([
        KeyBinding::new("f5", Refresh, ctx),
        KeyBinding::new("ctrl-r", Refresh, ctx),
        KeyBinding::new("alt-up", GoUp, ctx),
        KeyBinding::new("backspace", GoUp, ctx),
        KeyBinding::new("enter", OpenSelected, ctx),
        KeyBinding::new("delete", DeleteSelected, ctx),
        KeyBinding::new("f2", RenameSelected, ctx),
        KeyBinding::new("ctrl-c", CopySelected, ctx),
        KeyBinding::new("ctrl-x", CutSelected, ctx),
        KeyBinding::new("ctrl-v", Paste, ctx),
        KeyBinding::new("ctrl-a", SelectAll, ctx),
        KeyBinding::new("ctrl-shift-n", NewFolder, ctx),
        KeyBinding::new("ctrl-u", Upload, ctx),
        KeyBinding::new("ctrl-d", Download, ctx),
        KeyBinding::new("up", SelectPrev, ctx),
        KeyBinding::new("down", SelectNext, ctx),
        KeyBinding::new("escape", ClearSelection, ctx),
        KeyBinding::new("ctrl-q", Quit, None),
    ]);
    cx.on_action(|_: &Quit, cx| cx.quit());
}
