use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

use anyhow::anyhow;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use bytes::Bytes;
use get_if_addrs::get_if_addrs;
use hkdf::Hkdf;
use num_bigint::{BigUint, ToBigInt};
use p256::elliptic_curve::rand_core::OsRng;
use p256::{PublicKey, SecretKey};
use rand::{Rng, RngCore};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;
use ts_rs::TS;

use crate::CUSTOM_DOWNLOAD;

#[derive(Debug, Clone, Deserialize, PartialEq, Serialize, TS)]
#[ts(export)]
#[allow(dead_code)]
pub enum DeviceType {
    Unknown = 0,
    Phone = 1,
    Tablet = 2,
    Laptop = 3,
}

#[allow(dead_code)]
impl DeviceType {
    pub fn from_raw_value(value: u8) -> Self {
        match value {
            0 => DeviceType::Unknown,
            1 => DeviceType::Phone,
            2 => DeviceType::Tablet,
            3 => DeviceType::Laptop,
            _ => DeviceType::Unknown,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, TS)]
#[ts(export)]
pub struct RemoteDeviceInfo {
    pub name: String,
    pub device_type: DeviceType,
}

impl RemoteDeviceInfo {
    pub fn serialize(&self) -> Vec<u8> {
        // 1 byte: Version(3 bits)|Visibility(1 bit)|Device Type(3 bits)|Reserved(1 bit)
        let mut endpoint_info: Vec<u8> = vec![((self.device_type.clone() as u8) << 1) & 0b111];

        // 16 bytes: unknown random bytes
        endpoint_info.extend((0..16).map(|_| rand::rng().random_range(0..=255)));

        // Device name in UTF-8 prefixed with 1-byte length
        let mut name_chars = self.name.as_bytes().to_vec();
        if name_chars.len() > 255 {
            name_chars.truncate(255);
        }
        endpoint_info.push(name_chars.len() as u8);
        endpoint_info.extend(name_chars);

        endpoint_info
    }
}

pub fn gen_mdns_name(endpoint_id: [u8; 4]) -> String {
    let mut name_b = Vec::new();

    let pcp: [u8; 1] = [0x23];
    name_b.extend_from_slice(&pcp);

    name_b.extend_from_slice(&endpoint_id);

    let service_id: [u8; 3] = [0xFC, 0x9F, 0x5E];
    name_b.extend_from_slice(&service_id);

    let unknown_bytes: [u8; 2] = [0x00, 0x00];
    name_b.extend_from_slice(&unknown_bytes);

    URL_SAFE_NO_PAD.encode(&name_b)
}

pub fn gen_mdns_endpoint_info(device_type: u8, device_name: &str) -> String {
    let mut record = Vec::new();

    // 1 byte: Version(3 bits)|Visibility(1 bit)|Device Type(3 bits)|Reserved(1 bits)
    // Device types: unknown=0, phone=1, tablet=2, laptop=3
    record.push(device_type << 1);

    let unknown_bytes = rand::rng().random::<[u8; 16]>();
    record.extend_from_slice(&unknown_bytes);

    let device_name = device_name.as_bytes();
    let length = device_name.len() as u8;
    record.push(length);
    record.extend_from_slice(device_name);

    URL_SAFE_NO_PAD.encode(&record)
}

/// Name to show for a discovered endpoint: the advertised display name, or
/// the mDNS hostname (without the `.local.` suffix) when the compact n=
/// record carries no name.
pub fn mdns_display_name(name: String, hostname: &str) -> String {
    if !name.is_empty() {
        return name;
    }
    hostname
        .trim_end_matches('.')
        .trim_end_matches(".local")
        .to_string()
}

/// Remembers the last real display name seen per endpoint id (`ip:port`).
/// Android phones alternate between compact n= records (no name) and long ones
/// (with the name) for the same endpoint, and pick a new mDNS hostname each
/// time Quick Share is reopened, so without this the device keeps flipping
/// back to its hostname. The names can be saved to disk so that a later
/// session shows them before the phone sends the long record again.
#[derive(Default)]
pub struct KnownNames {
    names: HashMap<String, String>,
    dirty: bool,
}

impl KnownNames {
    /// Returns the display name to show for the endpoint `id` announced with
    /// `name` (possibly empty) and the mDNS `hostname`: `Name (hostname)` if
    /// this record or a previous one carried the real name, else the hostname.
    pub fn resolve(&mut self, id: &str, name: String, hostname: &str) -> String {
        let host = mdns_display_name(String::new(), hostname);
        if !name.is_empty() {
            let name = name.replace(['\t', '\n', '\r'], " ");
            if self.names.get(id) != Some(&name) {
                self.names.insert(id.to_string(), name.clone());
                self.dirty = true;
            }
            return format!("{name} ({host})");
        }
        match self.names.get(id) {
            Some(known) => format!("{known} ({host})"),
            None => host,
        }
    }

    /// True when a name was learned since the last `save_to`.
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Reads the names saved by `save_to`. A missing or unreadable file just
    /// gives an empty set.
    pub fn load_from(path: &Path) -> Self {
        let mut names = HashMap::new();
        if let Ok(text) = std::fs::read_to_string(path) {
            for line in text.lines() {
                if let Some((id, name)) = line.split_once('\t') {
                    if !id.is_empty() && !name.is_empty() {
                        names.insert(id.to_string(), name.to_string());
                    }
                }
            }
        }
        Self {
            names,
            dirty: false,
        }
    }

    /// Writes the names as `id<TAB>name` lines, creating the parent directory.
    pub fn save_to(&mut self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut entries: Vec<_> = self.names.iter().collect();
        entries.sort();
        let text: String = entries
            .into_iter()
            .map(|(id, name)| format!("{id}\t{name}\n"))
            .collect();
        std::fs::write(path, text)?;
        self.dirty = false;
        Ok(())
    }

    /// Where the names are saved by default: `$XDG_CACHE_HOME/rquickshare/known_names.tsv`.
    pub fn default_path() -> Option<PathBuf> {
        directories::BaseDirs::new()
            .map(|dirs| dirs.cache_dir().join("rquickshare").join("known_names.tsv"))
    }
}

/// Reduces a file name sent by a remote device to a single, safe path
/// component: only the last component of any path is kept (so `../x`,
/// `/etc/x` and `dir\\x` become `x`), control characters are dropped, and
/// an empty result (`""`, `.`, `..`, `/`) becomes `unnamed`. Without this a
/// sender could write outside the download directory.
pub fn safe_file_name(name: &str) -> String {
    let last = name.rsplit(|c| c == '/' || c == '\\').next().unwrap_or("");
    let cleaned: String = last.chars().filter(|c| !c.is_control()).collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        "unnamed".to_string()
    } else {
        cleaned
    }
}

pub fn parse_mdns_endpoint_info(encoded_str: &str) -> Result<(DeviceType, String), anyhow::Error> {
    let decoded_bytes = URL_SAFE_NO_PAD.decode(encoded_str)?;
    // 17 bytes: 1 byte of type/visibility + 16 bytes of endpoint id/salt.
    // Some devices (e.g. Samsung phones running Google's Quick Share) only
    // advertise this prefix over mDNS, without the name length and the name.
    if decoded_bytes.len() < 17 {
        return Err(anyhow!("Invalid data length"));
    }

    let device_type = (decoded_bytes[0] >> 1) & 0x7;
    if decoded_bytes.len() == 17 {
        return Ok((DeviceType::from_raw_value(device_type), String::new()));
    }

    let name_length = decoded_bytes[17] as usize;
    if 18 + name_length > decoded_bytes.len() {
        return Err(anyhow!("Invalid name length"));
    }

    let device_name_bytes = &decoded_bytes[18..18 + name_length];
    let device_name = String::from_utf8(device_name_bytes.to_vec())?;

    Ok((DeviceType::from_raw_value(device_type), device_name))
}

pub async fn stream_read_exact(
    socket: &mut TcpStream,
    buf: &mut [u8],
) -> Result<(), anyhow::Error> {
    match socket.read_exact(buf).await {
        Ok(_) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

pub fn gen_ecdsa_keypair() -> (SecretKey, PublicKey) {
    let secret_key = SecretKey::random(&mut OsRng);
    let public_key = secret_key.public_key();

    (secret_key, public_key)
}

pub fn encode_point(unsigned: Bytes) -> Result<Vec<u8>, anyhow::Error> {
    let big_int = BigUint::from_bytes_be(&unsigned)
        .to_bigint()
        .ok_or_else(|| anyhow!("Failed to convert to bigint"))?;

    Ok(big_int.to_signed_bytes_be())
}

pub fn hkdf_extract_expand(
    salt: &[u8],
    input: &[u8],
    info: &[u8],
    output_len: usize,
) -> Result<Vec<u8>, anyhow::Error> {
    let hkdf = Hkdf::<Sha256>::new(Some(salt), input);
    let mut okm = vec![0u8; output_len];
    hkdf.expand(info, &mut okm)
        .map_err(|e| anyhow!("HKDF expand failed: {}", e))?;
    Ok(okm)
}

pub fn to_four_digit_string(bytes: &Vec<u8>) -> String {
    let k_hash_modulo = 9973;
    let k_hash_base_multiplier = 31;

    let mut hash = 0;
    let mut multiplier = 1;
    for &byte in bytes {
        let byte = byte as i8 as i32;
        hash = (hash + byte * multiplier) % k_hash_modulo;
        multiplier = (multiplier * k_hash_base_multiplier) % k_hash_modulo;
    }

    format!("{:04}", hash.abs())
}

pub fn gen_random(size: usize) -> Vec<u8> {
    let mut data = vec![0; size];
    rand::rng().fill_bytes(&mut data);

    data
}

pub fn get_hostname() -> String {
    hostname::get()
        .ok()
        .and_then(|h| h.into_string().ok())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| String::from("Unknown"))
}

pub fn get_download_dir() -> PathBuf {
    let cdown = CUSTOM_DOWNLOAD.read();
    match cdown {
        Ok(mg) => {
            if mg.is_some() {
                return mg.as_ref().unwrap().to_path_buf();
            }
        }
        Err(_) => {
            // TODO
        }
    }

    if let Some(user_dirs) = directories::UserDirs::new() {
        if let Some(dd) = user_dirs.download_dir() {
            return dd.to_path_buf();
        }

        return user_dirs.home_dir().to_path_buf();
    }

    Path::new("/").to_path_buf()
}

pub fn is_not_self_ip(ip_address: &Ipv4Addr) -> bool {
    if let Ok(if_addrs) = get_if_addrs() {
        for if_addr in if_addrs {
            if if_addr.ip() == *ip_address {
                return false;
            }
        }
    }

    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_compact_mdns_info_without_name() {
        // Real n= record advertised by a Samsung phone running Google's
        // Quick Share: a 17-byte prefix with no name length and no name.
        let parse_info = parse_mdns_endpoint_info("MvPQgnpsKGauFgCi_B4tB0s").unwrap();

        assert_eq!(parse_info.0, DeviceType::Phone);
        assert_eq!(parse_info.1, "");
    }

    #[test]
    fn test_mdns_display_name_falls_back_to_hostname() {
        assert_eq!(
            mdns_display_name("Kira Foxybyte".to_string(), "Android_JAFGJD3I.local."),
            "Kira Foxybyte"
        );
        assert_eq!(
            mdns_display_name(String::new(), "Android_JAFGJD3I.local."),
            "Android_JAFGJD3I"
        );
        assert_eq!(mdns_display_name(String::new(), "pixel.local"), "pixel");
    }

    #[test]
    fn test_gen_and_parse_mdns_info() {
        let device_name = "a_device_name";
        let device_type = DeviceType::Laptop;

        dbg!(&device_type);
        dbg!(device_type.clone() as u8);

        let info = gen_mdns_endpoint_info(device_type.clone() as u8, device_name);
        let parse_info = parse_mdns_endpoint_info(&info).unwrap();

        assert_eq!(parse_info.1, device_name);
        assert_eq!(parse_info.0, device_type);
    }
}

#[cfg(test)]
mod known_names_tests {
    use super::*;

    const ID: &str = "192.168.0.185:53601";

    #[test]
    fn known_names_keep_the_real_name_for_compact_records() {
        let mut names = KnownNames::default();
        // First announcement is compact: only the hostname is known.
        assert_eq!(
            names.resolve(ID, String::new(), "Android_VO9RJ6FX.local."),
            "Android_VO9RJ6FX"
        );
        // A long announcement brings the real name; the hostname stays visible.
        assert_eq!(
            names.resolve(ID, "Kira Foxybyte".to_string(), "Android_VO9RJ6FX.local."),
            "Kira Foxybyte (Android_VO9RJ6FX)"
        );
        // The next compact announcement must not drop it.
        assert_eq!(
            names.resolve(ID, String::new(), "Android_VO9RJ6FX.local."),
            "Kira Foxybyte (Android_VO9RJ6FX)"
        );
        // The phone picks a new mDNS hostname when Quick Share is reopened,
        // but keeps its ip:port, so the name survives and the hostname follows.
        assert_eq!(
            names.resolve(ID, String::new(), "Android_IEYSPSV7.local."),
            "Kira Foxybyte (Android_IEYSPSV7)"
        );
        // Another endpoint is still resolved by its own hostname.
        assert_eq!(
            names.resolve("192.168.0.20:53601", String::new(), "pixel.local."),
            "pixel"
        );
    }

    #[test]
    fn known_names_take_a_renamed_device_right_away() {
        let mut names = KnownNames::default();
        names.resolve(ID, "Kira Foxybyte".to_string(), "Android_X.local.");
        assert_eq!(
            names.resolve(ID, "Kira Nueva".to_string(), "Android_X.local."),
            "Kira Nueva (Android_X)"
        );
        assert!(names.is_dirty());
        assert_eq!(
            names.resolve(ID, String::new(), "Android_X.local."),
            "Kira Nueva (Android_X)"
        );
    }
}

#[cfg(test)]
mod known_names_persistence_tests {
    use super::*;

    const ID: &str = "192.168.0.185:53601";

    fn tmp_file(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rqs_lib-known-names-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(name)
    }

    #[test]
    fn known_names_survive_a_restart() {
        let path = tmp_file("survive.json");
        let _ = std::fs::remove_file(&path);

        let mut names = KnownNames::load_from(&path);
        names.resolve(ID, "Kira Foxybyte".to_string(), "Android_VO9RJ6FX.local.");
        names.save_to(&path).unwrap();

        // A fresh instance (new app session) already knows the name, even
        // when the phone only sends compact records.
        let mut again = KnownNames::load_from(&path);
        assert_eq!(
            again.resolve(ID, String::new(), "Android_WBF7Y4LB.local."),
            "Kira Foxybyte (Android_WBF7Y4LB)"
        );
    }

    #[test]
    fn known_names_load_from_a_missing_or_broken_file_is_empty() {
        let missing = tmp_file("missing.json");
        let _ = std::fs::remove_file(&missing);
        let mut names = KnownNames::load_from(&missing);
        assert_eq!(
            names.resolve(ID, String::new(), "Android_X.local."),
            "Android_X"
        );

        let broken = tmp_file("broken.json");
        std::fs::write(&broken, "{not json").unwrap();
        let mut names = KnownNames::load_from(&broken);
        assert_eq!(
            names.resolve(ID, String::new(), "Android_X.local."),
            "Android_X"
        );
    }

    #[test]
    fn known_names_only_need_saving_after_learning_a_name() {
        let mut names = KnownNames::default();
        assert!(!names.is_dirty());
        names.resolve(ID, String::new(), "Android_X.local.");
        assert!(!names.is_dirty());
        names.resolve(ID, "Kira Foxybyte".to_string(), "Android_X.local.");
        assert!(names.is_dirty());
        // Seeing the same name again changes nothing.
        let path = tmp_file("dirty.json");
        names.save_to(&path).unwrap();
        assert!(!names.is_dirty());
        names.resolve(ID, "Kira Foxybyte".to_string(), "Android_X.local.");
        assert!(!names.is_dirty());
    }
}

#[cfg(test)]
mod safe_file_name_tests {
    use super::*;

    #[test]
    fn plain_names_are_kept() {
        assert_eq!(safe_file_name("foto.jpg"), "foto.jpg");
        assert_eq!(safe_file_name("Foto ñandú 🦊.jpg"), "Foto ñandú 🦊.jpg");
        assert_eq!(safe_file_name(".hidden"), ".hidden");
    }

    #[test]
    fn paths_are_reduced_to_their_last_component() {
        assert_eq!(safe_file_name("../../.bashrc"), ".bashrc");
        assert_eq!(safe_file_name("/etc/passwd"), "passwd");
        assert_eq!(safe_file_name("a/b/c.txt"), "c.txt");
        assert_eq!(safe_file_name("dir\\evil.exe"), "evil.exe");
    }

    #[test]
    fn empty_dots_and_control_characters_get_a_fallback_or_are_stripped() {
        assert_eq!(safe_file_name(""), "unnamed");
        assert_eq!(safe_file_name(".."), "unnamed");
        assert_eq!(safe_file_name("."), "unnamed");
        assert_eq!(safe_file_name("/"), "unnamed");
        assert_eq!(safe_file_name("a\nb.txt"), "ab.txt");
        assert_eq!(safe_file_name("a\0b"), "ab");
    }
}
