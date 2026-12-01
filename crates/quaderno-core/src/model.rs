//! 端末の API が返すデータ型。

use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Deserializer};

/// ルートフォルダ ("Document") の ID。
pub const ROOT_FOLDER_ID: &str = "root";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EntryType {
    Document,
    Folder,
    #[default]
    #[serde(other)]
    Unknown,
}

/// 端末上の文書またはフォルダ。
#[derive(Clone, Debug, Default, Deserialize)]
pub struct Entry {
    pub entry_id: String,
    pub entry_name: String,
    pub entry_type: EntryType,
    #[serde(default)]
    pub entry_path: String,
    #[serde(default)]
    pub parent_folder_id: Option<String>,
    /// 端末は数値を文字列で表す。
    #[serde(default, deserialize_with = "lenient_u64")]
    pub file_size: Option<u64>,
    #[serde(default)]
    pub created_date: Option<String>,
    #[serde(default)]
    pub modified_date: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default, deserialize_with = "lenient_u64")]
    pub total_page: Option<u64>,
    #[serde(default)]
    pub mime_type: Option<String>,
}

impl Entry {
    pub fn is_folder(&self) -> bool {
        self.entry_type == EntryType::Folder
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct EntryList {
    #[serde(default)]
    pub entry_list: Vec<Entry>,
}

/// `:8080/register/information` で認証なしに取得できる情報。
#[derive(Clone, Debug, Default, Deserialize)]
pub struct DeviceInfo {
    #[serde(default)]
    pub serial_number: Option<String>,
    #[serde(default)]
    pub model_name: Option<String>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl DeviceInfo {
    /// 人が読むための端末名。
    pub fn display_name(&self) -> String {
        let model = self
            .model_name
            .clone()
            .or_else(|| self.extra.get("model").and_then(|v| v.as_str()).map(str::to_owned))
            .unwrap_or_else(|| "Quaderno".into());
        match &self.serial_number {
            Some(sn) => format!("{model} ({sn})"),
            None => model,
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct BatteryStatus {
    #[serde(default, deserialize_with = "lenient_u64")]
    pub level: Option<u64>,
    #[serde(default)]
    pub plugged: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct StorageStatus {
    #[serde(default, deserialize_with = "lenient_u64")]
    pub capacity: Option<u64>,
    #[serde(default, deserialize_with = "lenient_u64")]
    pub available: Option<u64>,
}

/// 端末の設定 (`/system/configs/{key}`)。値は端末が返す文字列のまま持つ。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeviceSettings {
    /// スタンバイになるまでの分数。スタンバイにしない場合は `never`。
    pub timeout_to_standby: String,
    /// 日付の形式 (`yyyy/M/d` など)。
    pub date_format: String,
    /// 時刻の形式 (`24hour` または `12hour`)。
    pub time_format: String,
    /// タイムゾーン ID (`Asia/Tokyo` など)。
    pub timezone: String,
}

impl DeviceSettings {
    pub const KEYS: [&str; 4] = ["timeout_to_standby", "date_format", "time_format", "timezone"];

    /// `KEYS` の各キーの値への参照 (`KEYS` と同じ順)。
    pub fn values_mut(&mut self) -> [&mut String; 4] {
        [&mut self.timeout_to_standby, &mut self.date_format, &mut self.time_format, &mut self.timezone]
    }

    /// `KEYS` と同じ順の値。
    pub fn values(&self) -> [&str; 4] {
        [&self.timeout_to_standby, &self.date_format, &self.time_format, &self.timezone]
    }

    /// `self` から `new` で値が変わったキーと、その新しい値。
    pub fn changes<'a>(&self, new: &'a DeviceSettings) -> Vec<(&'static str, &'a str)> {
        Self::KEYS
            .into_iter()
            .zip(self.values().into_iter().zip(new.values()))
            .filter(|(_, (old, new))| old != new)
            .map(|(key, (_, new))| (key, new))
            .collect()
    }
}

/// Wi-Fi のネットワーク。保存済みのネットワーク、検索で見つかったネットワーク、接続状態のどれにも
/// 使う。端末は SSID を Base64 で返すが、ここでは復号した文字列で持つ。
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct WifiNetwork {
    #[serde(default, deserialize_with = "base64_ssid")]
    pub ssid: String,
    /// `nonsec` (なし)、`psk` (WPA/WPA2 パーソナル)、`eap` (802.1X)。
    #[serde(default)]
    pub security: String,
    /// `2.4ghz` または `5ghz` (検索結果と接続状態だけ)。
    #[serde(default)]
    pub frequency_band: Option<String>,
    /// `connected`、`connecting`、`disabled`、`none` など (接続状態だけ)。
    #[serde(default)]
    pub state: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct WifiNetworkList {
    #[serde(default)]
    pub aplist: Vec<WifiNetwork>,
}

/// SSID を Base64 として復号する。Base64 でなければそのまま使う。
fn base64_ssid<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    use base64::Engine;
    let raw = String::deserialize(d)?;
    Ok(base64::engine::general_purpose::STANDARD
        .decode(&raw)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .unwrap_or(raw))
}

/// 登録するネットワークの設定 (`/system/controls/wifi_accesspoints/register`)。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WifiConfig {
    pub ssid: String,
    /// `nonsec`、`psk`、`eap`。
    pub security: String,
    /// PSK のパスフレーズ、または 802.1X のパスワード。
    pub password: String,
    /// 固定 IP アドレス。`None` なら DHCP で取得する。
    pub static_ip: Option<StaticIp>,
    pub proxy: Option<Proxy>,
    /// 802.1X の設定 (`security` が `eap` のときだけ)。
    pub eap: Option<EapConfig>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StaticIp {
    pub address: String,
    /// プレフィックス長 (`24` など)。
    pub prefix_len: u8,
    pub gateway: String,
    pub dns1: String,
    pub dns2: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Proxy {
    pub host: String,
    pub port: u16,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EapConfig {
    /// EAP の方式 (`peap`)。
    pub method: String,
    /// 内部認証 (`mschapv2` など)。
    pub phase2: String,
    pub identity: String,
    pub anonymous_identity: String,
}

impl WifiConfig {
    /// 登録の API に送る JSON。SSID は Base64 にし、値はすべて文字列で送る。
    pub fn to_json(&self) -> serde_json::Value {
        use base64::Engine;
        let ip = self.static_ip.clone().unwrap_or_default();
        let mut body = serde_json::json!({
            "ssid": base64::engine::general_purpose::STANDARD.encode(&self.ssid),
            "security": self.security,
            "passwd": self.password,
            "dhcp": self.static_ip.is_none().to_string(),
            "static_address": ip.address,
            "network_mask": if self.static_ip.is_some() { ip.prefix_len.to_string() } else { String::new() },
            "gateway": ip.gateway,
            "dns1": ip.dns1,
            "dns2": ip.dns2,
            "proxy": self.proxy.is_some().to_string(),
        });
        if let Some(proxy) = &self.proxy {
            body["proxy_host"] = proxy.host.clone().into();
            body["proxy_port"] = proxy.port.to_string().into();
        }
        if let Some(eap) = &self.eap {
            body["eap"] = eap.method.clone().into();
            body["eap_phase2"] = eap.phase2.clone().into();
            body["eap_id"] = eap.identity.clone().into();
            body["eap_anid"] = eap.anonymous_identity.clone().into();
            // 証明書の項目に何を入れるかは分かっていないので、端末で保存したときと同じく空にする。
            body["eap_cacert"] = "".into();
            body["eap_cert"] = "".into();
        }
        body
    }
}

/// 端末の Wi-Fi の状態。
#[derive(Clone, Debug, Default)]
pub struct WifiStatus {
    pub enabled: bool,
    /// 接続中 (または接続しようとしている) のネットワーク。
    pub current: Option<WifiNetwork>,
    pub saved: Vec<WifiNetwork>,
}

fn lenient_u64<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    let v = Option::<serde_json::Value>::deserialize(d)?;
    Ok(match v {
        Some(serde_json::Value::Number(n)) => n.as_u64(),
        Some(serde_json::Value::String(s)) => s.trim().parse().ok(),
        _ => None,
    })
}

/// バイト数を表示用に整形する (`1.2 MB`)。
pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 { format!("{bytes} B") } else { format!("{value:.1} {}", UNITS[unit]) }
}

/// 端末の ISO-8601 タイムスタンプ (`2024-01-02T03:04:05Z`) を `2024-01-02 03:04` に整形する。
pub fn format_date(date: &str) -> String {
    let d = date.replace('T', " ");
    d.get(..16).map(str::to_owned).unwrap_or(d)
}

/// 時刻を ISO 8601 の UTC (`2024-01-02T03:04:05Z`) で表す。端末の日時の設定に使う。
pub fn format_utc(time: SystemTime) -> String {
    let secs = time.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    // 1970-01-01 からの日数を暦日に変換する (Howard Hinnant の civil_from_days)。
    let days = secs / 86_400;
    let rem = secs % 86_400;
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn parse_entries() {
        let json = r#"{"count":"2","entry_list":[
            {"entry_id":"a","entry_name":"x.pdf","entry_type":"document","entry_path":"Document/x.pdf",
             "file_size":"71028218","modified_date":"2024-01-02T03:04:05Z","total_page":"12"},
            {"entry_id":"b","entry_name":"Notes","entry_type":"folder","entry_path":"Document/Notes","is_new":"false"}
        ]}"#;
        let list: EntryList = serde_json::from_str(json).unwrap();
        assert_eq!(list.entry_list.len(), 2);
        assert_eq!(list.entry_list[0].file_size, Some(71028218));
        assert_eq!(list.entry_list[0].total_page, Some(12));
        assert!(list.entry_list[1].is_folder());
        assert_eq!(list.entry_list[1].file_size, None);
    }

    #[test]
    fn sizes_and_dates() {
        assert_eq!(format_size(10), "10 B");
        assert_eq!(format_size(1536), "1.5 KB");
        assert_eq!(format_date("2024-01-02T03:04:05Z"), "2024-01-02 03:04");
        assert_eq!(format_utc(UNIX_EPOCH), "1970-01-01T00:00:00Z");
        assert_eq!(format_utc(UNIX_EPOCH + Duration::from_secs(1_709_208_245)), "2024-02-29T12:04:05Z");
    }

    #[test]
    fn wifi_ssid() {
        let list: WifiNetworkList = serde_json::from_str(
            r#"{"aplist": [{"ssid": "44GC44GE44GG", "security": "psk"}, {"ssid": "plain", "security": "nonsec"}]}"#,
        )
        .unwrap();
        assert_eq!(list.aplist[0].ssid, "あいう");
        assert_eq!(list.aplist[1].ssid, "plain");
    }

    #[test]
    fn wifi_config_json() {
        let psk =
            WifiConfig {
                ssid: "あいう".into(), security: "psk".into(), password: "pw".into(), ..Default::default()
            };
        assert_eq!(
            psk.to_json(),
            serde_json::json!({
                "ssid": "44GC44GE44GG", "security": "psk", "passwd": "pw", "dhcp": "true", "static_address": "",
                "network_mask": "", "gateway": "", "dns1": "", "dns2": "", "proxy": "false",
            })
        );
        let eap = WifiConfig {
            security: "eap".into(),
            static_ip: Some(StaticIp { address: "192.168.0.10".into(), prefix_len: 24, ..Default::default() }),
            proxy: Some(Proxy { host: "proxy.example".into(), port: 8080 }),
            eap: Some(EapConfig { method: "peap".into(), phase2: "mschapv2".into(), ..Default::default() }),
            ..psk
        };
        let json = eap.to_json();
        assert_eq!(json["dhcp"], "false");
        assert_eq!(json["network_mask"], "24");
        assert_eq!(json["proxy"], "true");
        assert_eq!(json["proxy_port"], "8080");
        assert_eq!(json["eap_phase2"], "mschapv2");
        assert_eq!(json["eap_cert"], "");
    }

    #[test]
    fn settings_changes() {
        let old = DeviceSettings { time_format: "24hour".into(), ..Default::default() };
        let new = DeviceSettings { date_format: "M/d/yyyy".into(), timezone: "Asia/Tokyo".into(), ..old.clone() };
        assert_eq!(old.changes(&new), vec![("date_format", "M/d/yyyy"), ("timezone", "Asia/Tokyo")]);
        assert!(new.changes(&new).is_empty());
    }
}
