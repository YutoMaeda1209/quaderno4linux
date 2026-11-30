//! 起動時に GitHub のリリースを見て、新しいバージョンが出ているか確かめる。

use std::time::Duration;

use anyhow::Context as _;
use gpui_kit::{Context, Window};
use serde::Deserialize;

use crate::app::QuadernoApp;

/// 実行中のものより新しいリリース。
pub struct Release {
    pub version: String,
    pub url: String,
}

#[derive(Deserialize)]
struct LatestRelease {
    tag_name: String,
    html_url: String,
}

impl QuadernoApp {
    /// 新しいリリースがあれば通知する。オフラインのことも多いので、確かめられなかったときはログに
    /// だけ書く。端末の操作を妨げないよう、`run_task` を使わずに裏で実行する。
    pub fn check_for_updates(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let task = cx.background_executor().spawn(async { latest_release() });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(Some(release)) => this.notify_update(&release, window, cx),
                Ok(None) => log::info!("最新のバージョンを使っています"),
                Err(e) => log::warn!("新しいバージョンを確認できません: {e:#}"),
            });
        })
        .detach();
    }
}

/// GitHub の最新のリリース (ドラフトとプレリリースを除く) が実行中のものより新しければ返す。
fn latest_release() -> anyhow::Result<Option<Release>> {
    let repo = env!("CARGO_PKG_REPOSITORY")
        .strip_prefix("https://github.com/")
        .context("リポジトリの URL が GitHub のものではありません")?;
    let client = reqwest::blocking::Client::builder()
        .user_agent(concat!("quaderno4linux/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(10))
        .build()?;
    let release: LatestRelease = client
        .get(format!("https://api.github.com/repos/{repo}/releases/latest"))
        .header("Accept", "application/vnd.github+json")
        .send()?
        .error_for_status()?
        .json()?;
    let current = parse_version(env!("CARGO_PKG_VERSION")).context("実行中のバージョンを解釈できません")?;
    let latest = parse_version(&release.tag_name)
        .with_context(|| format!("リリースのタグ {} をバージョンとして解釈できません", release.tag_name))?;
    Ok((latest > current).then_some(Release { version: release.tag_name, url: release.html_url }))
}

/// `v1.2.3` または `1.2.3` を解釈する。
fn parse_version(s: &str) -> Option<(u64, u64, u64)> {
    let mut parts = s.strip_prefix('v').unwrap_or(s).split('.').map(|p| p.parse().ok());
    let version = (parts.next()??, parts.next()??, parts.next()??);
    parts.next().is_none().then_some(version)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_versions() {
        assert_eq!(parse_version("v0.2.0"), Some((0, 2, 0)));
        assert_eq!(parse_version("1.10.3"), Some((1, 10, 3)));
        assert!(parse_version(env!("CARGO_PKG_VERSION")).is_some());
        assert_eq!(parse_version("v1.2"), None);
        assert_eq!(parse_version("v1.2.3.4"), None);
        assert_eq!(parse_version("v1.2.3-rc.1"), None);
        assert_eq!(parse_version("latest"), None);
    }

    #[test]
    fn compares_numerically() {
        assert!(parse_version("v0.10.0") > parse_version("v0.9.9"));
        assert!(parse_version("v1.0.0") > parse_version("v0.99.0"));
    }
}
