//! What the member program and the server program share.
use std::{
    fs,
    io::{ErrorKind, Read, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;
use url::Url;

pub mod api;
pub mod chat;
pub mod cli;
pub mod creds;
pub mod discord;
pub mod enroll;
pub mod files;
pub mod policy;
pub mod remote;
pub mod telemetry;
pub mod terminal;
pub mod tg;

/// The project's name. Directories, environment variables, the SSH prefix, signatures
/// and file cards all derive from it; the only other place is Cargo.toml.
pub const APP: &str = "roost";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// `ROOST_<NAME>` from the environment.
pub fn setting(name: &str) -> Option<String> {
    std::env::var(format!("{}_{name}", APP.to_uppercase()))
        .ok()
        .filter(|v| !v.is_empty())
}

/// Seconds since 1970.
pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

/// Debug builds can be told that one side ("server" or "daemon") sleeps through the end of
/// a visit, which is how the tests prove that the other side alone is enough.
pub fn oversleeps(side: &str) -> bool {
    cfg!(debug_assertions) && setting("TEST_OVERSLEEP").as_deref() == Some(side)
}

/// A name that is a single, ordinary file name on every system.
pub fn safe_component(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_uppercase();
    !name.is_empty()
        && name.len() <= 240
        && !name.ends_with(['.', ' '])
        && !name.contains(['\\', '/', ':', '*', '?', '"', '<', '>', '|'])
        && !name.chars().any(char::is_control)
        && !matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        && !((stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.len() == 4
            && stem.as_bytes()[3].is_ascii_digit())
}

/// How a computer's name is written on the command line and in SSH: lower case, with
/// spaces and symbols as `-`.
pub fn slug(name: &str) -> String {
    name.trim()
        .chars()
        .map(|c| match c {
            c if c.is_ascii() => match c.is_ascii_alphanumeric() {
                true => c.to_ascii_lowercase(),
                false => '-',
            },
            c if c.is_alphanumeric() => c,
            _ => '-',
        })
        .collect()
}

/// Canonical external address without a trailing slash; also bound to device logins.
pub fn site_url(input: &str) -> Result<String> {
    let url = Url::parse(input.trim())?;
    let prefix = url.path().strip_suffix('/').unwrap_or(url.path());
    let mount = prefix.strip_prefix('/').unwrap_or(prefix);
    ensure!(
        url.domain().is_some()
            && (url.scheme() == "https"
                || (url.scheme() == "http" && url.domain() == Some("localhost")))
            && url.username().is_empty()
            && url.password().is_none()
            && (prefix.is_empty()
                || (!mount.is_empty()
                    && mount.len() <= 64
                    && mount
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))))
            && url.query().is_none()
            && url.fragment().is_none(),
        "网址要用 https://域名/路径（本机测试可以用 http://localhost:端口）"
    );
    Ok(format!("{}{prefix}", url.origin().ascii_serialization()))
}

pub fn encode(data: impl AsRef<[u8]>) -> String {
    URL_SAFE_NO_PAD.encode(data)
}

pub fn decode(text: &str) -> Result<Vec<u8>> {
    Ok(URL_SAFE_NO_PAD.decode(text)?)
}

pub fn digest(data: impl AsRef<[u8]>) -> String {
    hex::encode(Sha256::digest(data))
}

pub fn file_digest(path: &Path) -> std::io::Result<String> {
    let mut source = fs::File::open(path)?;
    let mut bytes = vec![0; 1 << 20];
    let mut sha = Sha256::new();
    loop {
        let n = source.read(&mut bytes)?;
        if n == 0 {
            return Ok(hex::encode(sha.finalize()));
        }
        sha.update(&bytes[..n]);
    }
}

pub fn platform() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

/// Creates a directory only its owner can open, or proves that it already is one.
pub fn private_dir(path: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        builder.mode(0o700).create(path)?;
        ensure!(
            path.metadata()?.permissions().mode() & 0o077 == 0,
            "这个目录别的用户也能看，先执行 chmod 700：{}",
            path.display()
        );
    }
    #[cfg(windows)]
    {
        builder.create(path)?;
        only_me(path).context("没能把目录设成只有当前用户能看，所以没有保存任何凭据")?;
    }
    Ok(())
}

/// Windows has no 0700. This replaces the whole access list with one entry, for the current
/// user, named by SID so that localized account names do not matter. `icacls` can only
/// take away what is inherited, and leaves what a folder was given at birth.
#[cfg(windows)]
fn only_me(path: &Path) -> Result<()> {
    use std::{os::windows::ffi::OsStrExt, process::Command, ptr::null_mut};
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::{Authorization::*, *},
    };
    let out = Command::new("whoami")
        .args(["/user", "/fo", "csv", "/nh"])
        .output()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let sid = text
        .trim()
        .rsplit(',')
        .next()
        .map(|s| s.trim_matches('"'))
        .filter(|s| s.starts_with("S-1-"))
        .context("whoami")?;
    // Protected from inheriting; full access, passed on to files and folders inside.
    let list: Vec<u16> = format!("D:P(A;OICI;FA;;;{sid})\0").encode_utf16().collect();
    let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let (mut parsed, mut acl) = (null_mut(), null_mut());
    let (mut present, mut defaulted) = (0, 0);
    // SAFETY: both strings end in zero and outlive the calls; `acl` points into `parsed`,
    // which is freed last and only here.
    unsafe {
        let read = ConvertStringSecurityDescriptorToSecurityDescriptorW(
            list.as_ptr(),
            SDDL_REVISION_1,
            &mut parsed,
            null_mut(),
        );
        ensure!(read != 0, std::io::Error::last_os_error());
        let found = GetSecurityDescriptorDacl(parsed, &mut present, &mut acl, &mut defaulted);
        // Without a list everybody would have access.
        let done = match found != 0 && present != 0 && !acl.is_null() {
            true => SetNamedSecurityInfoW(
                path.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                acl,
                null_mut(),
            ),
            false => u32::MAX,
        };
        LocalFree(parsed);
        ensure!(done == 0, std::io::Error::from_raw_os_error(done as i32));
    }
    Ok(())
}

/// Windows refuses to open or replace a file for the moment another process has it. Such
/// a refusal passes, and must not be taken for a closed machine or a lost setting.
fn patiently<T>(mut attempt: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    let mut tries = 0;
    loop {
        match attempt() {
            Err(e) if cfg!(windows) && e.kind() == ErrorKind::PermissionDenied && tries < 10 => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(30));
            }
            result => return result,
        }
    }
}

/// Reads a JSON state file; a missing file is the default value.
pub fn load<T: DeserializeOwned + Default>(path: &Path) -> Result<T> {
    match patiently(|| fs::File::open(path)) {
        Ok(file) => serde_json::from_reader(file)
            .with_context(|| format!("文件内容损坏：{}", path.display())),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(e.into()),
    }
}

/// Replaces a JSON state file in one step. New files are private to their owner.
pub fn store(path: &Path, value: &impl Serialize) -> Result<()> {
    let mut temp = NamedTempFile::new_in(path.parent().context("缺少目录")?)?;
    serde_json::to_writer(&mut temp, value)?;
    temp.write_all(b"\n")?;
    temp.as_file().sync_all()?;
    let temp = temp.into_temp_path();
    patiently(|| fs::rename(&temp, path))?;
    Ok(())
}

/// The one secret a file holds. They come in files and never on the command line, where
/// other users could see them. Windows editors may put a mark (U+FEFF) in front.
pub fn secret(path: &Path) -> Result<String> {
    let text =
        fs::read_to_string(path).with_context(|| format!("读不到文件：{}", path.display()))?;
    let text = text.trim_start_matches('\u{feff}').trim();
    ensure!(
        !text.is_empty() && text.bytes().all(|b| b.is_ascii_graphic()),
        "{} 里应该只有一串凭据",
        path.display()
    );
    Ok(text.to_owned())
}

/// `--home`, then `ROOST_HOME`, then `~/.roost`.
pub fn home_dir(given: Option<PathBuf>) -> Result<PathBuf> {
    match given.or_else(|| setting("HOME").map(PathBuf::from)) {
        Some(path) => Ok(path),
        None => Ok(dirs::home_dir()
            .context("找不到用户目录，请用 --home 指定")?
            .join(format!(".{APP}"))),
    }
}

pub fn signing_input(site: &str, device: i64, nonce: &str) -> String {
    format!("{APP} device login v1\n{site}\n{device}\n{nonce}")
}

/// This computer's own key. The private half never leaves the machine.
#[derive(Serialize, Deserialize)]
pub struct Identity {
    pub server: String,
    pub device: i64,
    pub private_key: String,
}

impl Identity {
    pub fn read(home: &Path) -> Result<Self> {
        let file = fs::File::open(home.join("identity.json"))
            .with_context(|| format!("这台电脑还没登记，先运行 {APP} enroll"))?;
        serde_json::from_reader(file).context("identity.json 内容损坏")
    }
    fn pair(&self) -> Result<Ed25519KeyPair> {
        Ed25519KeyPair::from_pkcs8(&decode(&self.private_key)?)
            .map_err(|_| anyhow::anyhow!("设备密钥无效"))
    }
    pub fn sign(&self, input: &str) -> Result<String> {
        Ok(encode(self.pair()?.sign(input.as_bytes())))
    }
    pub fn public_key(&self) -> Result<String> {
        Ok(encode(self.pair()?.public_key()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_secret_is_alone_in_its_file() {
        let file = NamedTempFile::new().unwrap();
        for (text, expected) in [
            ("abc.def\n", Some("abc.def")),
            ("\u{feff}abc.def\r\n", Some("abc.def")),
            ("token: abc", None),
            ("", None),
        ] {
            fs::write(&file, text).unwrap();
            assert_eq!(secret(file.path()).ok().as_deref(), expected);
        }
    }

    #[test]
    fn only_plain_file_names_pass() {
        for good in ["a.txt", "报告 2026.pdf", ".profile", "x.tar.gz"] {
            assert!(safe_component(good), "{good}");
        }
        for bad in [
            "", "..", ".", "a/b", "a\\b", "c:x", "nul", "COM1.txt", "a\n", "end.", "end ",
        ] {
            assert!(!safe_component(bad), "{bad}");
        }
    }

    #[test]
    fn sites_are_canonical_and_https() {
        assert_eq!(
            site_url("https://A.example/roost/").unwrap(),
            "https://a.example/roost"
        );
        assert_eq!(
            site_url("http://localhost:9").unwrap(),
            "http://localhost:9"
        );
        for bad in [
            "http://a.example",
            "https://u:p@a.example",
            "https://a.example/x?y=1",
            "https://a.example/x/y",
            "https://1.2.3.4",
        ] {
            assert!(site_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn names_become_ssh_friendly() {
        assert_eq!(slug("Sydney #7"), "sydney--7");
        assert_eq!(slug("客厅 PC"), "客厅-pc");
    }

    #[cfg(windows)]
    #[test]
    fn a_private_directory_lists_only_the_current_user() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("private");
        private_dir(&dir).unwrap();
        fs::write(dir.join("inside"), "x").unwrap();
        for path in [dir.clone(), dir.join("inside")] {
            let out = std::process::Command::new("icacls")
                .arg(&path)
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&out.stdout);
            assert_eq!(text.matches(":(").count(), 1, "{text}");
        }
    }
}
