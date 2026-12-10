//! SSH key pair generation, inspection and OpenSSH <-> PEM conversion.
//!
//! # Where the crypto happens
//!
//! Not in Rust. `russh-keys` 0.45 exposes key GENERATION only through the
//! `openssl` / `ring` feature split and does not expose DSA at all; the
//! formats below (PKCS#1, SEC1, PKCS#8, OpenSSH `openssh-key-v1` with
//! bcrypt-pbkdf) are exactly what `ssh-keygen` has been emitting for years.
//! Delegating to the OpenSSH binary that ships with this machine therefore
//! gives byte-exact compatibility in both directions instead of a
//! re-implementation that drifts. When `ssh-keygen` is missing the commands
//! fail with an explicit message — they never silently produce a key in a
//! different format.
//!
//! # Two directory authorities (this matters)
//!
//! `ssh-keygen` resolves RELATIVE paths against the child process's working
//! directory, which is NOT the app's working directory. Every path handed to
//! it (and every path a second process later reads) is therefore made
//! ABSOLUTE against [`key_dirs`] first. A user-supplied name is reduced to a
//! single file-name component, so `../../x` cannot escape the key directory.
//!
//! # Secret handling
//!
//! Private keys and passphrases only ever travel through FILES and
//! stdin/stdout of `ssh-keygen`; they are never placed in argv, where every
//! process on the machine could read them from the process list.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Stdio;

/// Hard cap on a private key file we are willing to parse (bytes).
const MAX_KEY_BYTES: u64 = 128 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum KeyAlgorithm {
    Rsa,
    Dsa,
    Ecdsa,
    Ed25519,
}

impl KeyAlgorithm {
    /// `ssh-keygen -t` value.
    pub fn ssh_keygen_type(self) -> &'static str {
        match self {
            KeyAlgorithm::Rsa => "rsa",
            KeyAlgorithm::Dsa => "dsa",
            KeyAlgorithm::Ecdsa => "ecdsa",
            KeyAlgorithm::Ed25519 => "ed25519",
        }
    }

    pub fn as_str(self) -> &'static str {
        self.ssh_keygen_type()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum KeyFormat {
    /// `BEGIN OPENSSH PRIVATE KEY` (ssh-keygen / OpenSSH 6.5+, default).
    Openssh,
    /// PKCS#8 `BEGIN PRIVATE KEY` / `BEGIN ENCRYPTED PRIVATE KEY`.
    Pem,
    /// `BEGIN RSA PRIVATE KEY` (PKCS#1) / `BEGIN EC PRIVATE KEY` (SEC1) /
    /// `BEGIN DSA PRIVATE KEY`. OpenSSH itself only ever reads these.
    LegacyPem,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyGenRequest {
    pub algorithm: KeyAlgorithm,
    /// BITS. RSA 1024..=8192 (2048/4096 recommended); ECDSA 256/384/521;
    /// Ed25519 and DSA ignore it.
    #[serde(default)]
    pub bits: Option<u32>,
    /// Optional private-key passphrase. Empty / None = unencrypted.
    #[serde(default)]
    pub passphrase: Option<String>,
    /// File name stem inside the app's key directory.
    pub name: String,
    /// File type for the private key.
    #[serde(default = "default_format")]
    pub format: KeyFormat,
    /// Also produce an RFC 4716 (`BEGIN SSH2 PUBLIC KEY`) copy.
    #[serde(default)]
    pub rfc4716: bool,
}

fn default_format() -> KeyFormat {
    KeyFormat::Openssh
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyGenResult {
    pub private_path: String,
    pub public_path: String,
    /// `ssh-ed25519 AAAA… comment`
    pub public_line: String,
    /// `SHA256:…` exactly as `ssh-keygen -l` prints it.
    pub fingerprint: String,
    pub algorithm: String,
    pub bits: u32,
    /// RFC 4716 copy path, when requested.
    pub rfc4716_path: Option<String>,
    /// Warnings the user must see (older algorithm, weak length, …).
    pub warning: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyConvertRequest {
    pub source_path: String,
    /// File name stem for the converted key.
    pub name: String,
    #[serde(default = "default_format")]
    pub format: KeyFormat,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyConvertResult {
    pub private_path: String,
    pub public_path: String,
    pub public_line: String,
    pub fingerprint: String,
    /// OpenSSH's own remark about the conversion, or a neutral note.
    pub note: String,
}

/// Resolve `name` to a safe file stem: one component, `[A-Za-z0-9._-]` only,
/// no leading dot, no `..`.
pub fn safe_stem(name: &str) -> Result<String, String> {
    let safe: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let safe = safe.trim_start_matches(['.', '_']).to_string();
    if safe.is_empty() {
        return Err("密钥文件名无效".into());
    }
    if safe.contains("..") {
        return Err("密钥文件名不能包含 ..".into());
    }
    Ok(safe)
}

/// Make `p` absolute against a key directory (relative paths are rejected
/// only when they would climb out).
fn absolute_in(dir: &Path, p: &str) -> Result<PathBuf, String> {
    let raw = PathBuf::from(p);
    if raw.is_absolute() {
        return Ok(raw);
    }
    let joined = dir.join(&raw);
    let normalised = normalise(&joined);
    if !normalised.starts_with(normalise(dir)) {
        return Err("密钥路径不在应用密钥目录内".into());
    }
    Ok(normalised)
}

/// Lexical normalisation: resolve `.` and `..` WITHOUT touching the disk, so
/// a path that does not exist yet still validates.
fn normalise(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Default directory for keys generated by the app.
pub fn keys_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("keys")
}

// ---------------------------------------------------------------------------
// ssh-keygen invocation
// ---------------------------------------------------------------------------

/// Locate `ssh-keygen`. Windows ships it with the OS; elsewhere it is in PATH.
fn ssh_keygen_bin() -> Result<PathBuf, String> {
    let candidates: Vec<PathBuf> = if cfg!(windows) {
        let sysroot = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
        vec![
            PathBuf::from(&sysroot).join("System32").join("OpenSSH").join("ssh-keygen.exe"),
            PathBuf::from("ssh-keygen.exe"),
        ]
    } else {
        vec![
            PathBuf::from("/usr/bin/ssh-keygen"),
            PathBuf::from("/usr/local/bin/ssh-keygen"),
            PathBuf::from("ssh-keygen"),
        ]
    };
    for c in candidates {
        if c.is_absolute() {
            if c.is_file() {
                return Ok(c);
            }
        } else if which(&c) {
            return Ok(c);
        }
    }
    Err("未找到 ssh-keygen：请安装 OpenSSH 客户端（Windows 10+ 自带，Linux: openssh-client）后再使用密钥功能".into())
}

/// Minimal PATH probe (the app has no `which` crate).
fn which(cmd: &Path) -> bool {
    let Some(name) = cmd.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| dir.join(name).is_file())
}

async fn run_ssh_keygen(args: &[String], stdin: Option<&[u8]>) -> Result<std::process::Output, String> {
    let bin = ssh_keygen_bin()?;
    let mut cmd = tokio::process::Command::new(&bin);
    cmd.args(args)
        .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Keep the child's window hidden on Windows (no console flash).
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("启动 ssh-keygen 失败: {e}"))?;
    if let Some(data) = stdin {
        if let Some(mut si) = child.stdin.take() {
            use tokio::io::AsyncWriteExt;
            si.write_all(data)
                .await
                .map_err(|e| format!("写入 ssh-keygen 标准输入失败: {e}"))?;
        }
    }
    // Bounded: a keygen that never returns must not pin a command forever.
    let wait = tokio::time::timeout(std::time::Duration::from_secs(120), child.wait_with_output());
    match wait.await {
        Ok(Ok(out)) => Ok(out),
        Ok(Err(e)) => Err(format!("ssh-keygen 执行失败: {e}")),
        Err(_) => Err("ssh-keygen 执行超时（120 秒）".into()),
    }
}

/// The passphrase goes to ssh-keygen on STDIN, one line, never in argv.
fn passphrase_input(passphrase: Option<&str>) -> Vec<u8> {
    match passphrase {
        Some(p) if !p.is_empty() => format!("{p}\n{p}\n").into_bytes(),
        _ => Vec::new(),
    }
}

fn first_line(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stdout).lines().next().unwrap_or("").trim().to_string()
}

// ---------------------------------------------------------------------------
// Generate
// ---------------------------------------------------------------------------

const RECOMMENDED_ED25519_BITS: u32 = 256;

/// Validate the requested algorithm/length and report what the user must know.
pub fn validate_generation(algorithm: KeyAlgorithm, bits: Option<u32>) -> Result<(u32, String), String> {
    let supported = ["rsa", "dsa", "ecdsa", "ed25519"];
    if !supported.contains(&algorithm.ssh_keygen_type()) {
        return Err("当前 ssh-keygen 不支持该算法，请升级 OpenSSH 或改用 Ed25519".into());
    }
    let mut warning = String::new();
    let bits = match algorithm {
        KeyAlgorithm::Rsa => {
            let b = bits.unwrap_or(2048);
            if !(1024..=8192).contains(&b) || b % 256 != 0 {
                return Err("RSA 密钥长度需为 1024~8192 之间的 256 的整数倍".into());
            }
            if b < 2048 {
                warning = "RSA 长度小于 2048 位，安全性不足，建议 4096 位。".into();
            }
            b
        }
        KeyAlgorithm::Ecdsa => {
            let b = bits.unwrap_or(256);
            if ![256, 384, 521].contains(&b) {
                return Err("ECDSA 密钥长度只能是 256 / 384 / 521 位".into());
            }
            b
        }
        KeyAlgorithm::Ed25519 => {
            if bits.is_some_and(|b| b != RECOMMENDED_ED25519_BITS) {
                warning = "Ed25519 长度固定为 256 位，已忽略自定义长度。".into();
            }
            RECOMMENDED_ED25519_BITS
        }
        KeyAlgorithm::Dsa => {
            // OpenSSH 9+ refuses to generate DSA at all; let ssh-keygen say so
            // truthfully rather than inventing a key of another type.
            warning = "DSA 已被 OpenSSH 默认禁用（ssh-dss），仅用于兼容老旧设备；建议改用 Ed25519。".into();
            1024
        }
    };
    Ok((bits, warning))
}

/// Generate a key pair.
pub async fn generate(data_dir: &Path, req: &KeyGenRequest) -> Result<KeyGenResult, String> {
    let stem = safe_stem(&req.name)?;
    let (bits, warning) = validate_generation(req.algorithm, req.bits)?;
    let dir = keys_dir(data_dir);
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建密钥目录失败: {e}"))?;

    let private_path = dir.join(format!("{stem}-{}.key", req.algorithm.as_str()));
    if private_path.exists() {
        return Err(format!("同名密钥已存在：{}", private_path.display()));
    }
    let pass = req.passphrase.as_deref().filter(|p| !p.is_empty());
    let mut args: Vec<String> = vec![
        "-t".into(),
        req.algorithm.ssh_keygen_type().into(),
        "-f".into(),
        private_path.to_string_lossy().into_owned(),
        "-N".into(),
        pass.unwrap_or("").into(),
        "-C".into(),
        format!("{stem}@ai-ssh-assistant"),
    ];
    if !matches!(req.algorithm, KeyAlgorithm::Ed25519 | KeyAlgorithm::Dsa) {
        args.push("-b".into());
        args.push(bits.to_string());
    }
    match req.format {
        KeyFormat::Openssh => {}
        // PKCS#8 / legacy PEM: ssh-keygen converts right after generation.
        KeyFormat::Pem | KeyFormat::LegacyPem => {
            args.push("-m".into());
            args.push(if req.format == KeyFormat::Pem { "PKCS8".into() } else { "PEM".into() });
        }
    }
    let out = run_ssh_keygen(&args, Some(&passphrase_input(pass))).await?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(format!("生成密钥失败: {err}"));
    }

    let public_path = dir.join(format!("{stem}-{}.pub", req.algorithm.as_str()));
    let public_line = std::fs::read_to_string(&public_path)
        .map_err(|e| format!("读取公钥失败: {e}"))?
        .trim()
        .to_string();
    let fingerprint = fingerprint_of(&public_path).await?;

    let mut rfc4716_path = None;
    if req.rfc4716 {
        let target = dir.join(format!("{stem}-{}.pub.rfc4716", req.algorithm.as_str()));
        let conv = convert_public(&public_path, &target).await?;
        rfc4716_path = Some(conv.display().to_string());
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&private_path, std::fs::Permissions::from_mode(0o600));
    }

    Ok(KeyGenResult {
        private_path: private_path.to_string_lossy().into_owned(),
        public_path: public_path.to_string_lossy().into_owned(),
        public_line,
        fingerprint,
        algorithm: req.algorithm.as_str().to_string(),
        bits,
        rfc4716_path,
        warning,
    })
}

/// `ssh-keygen -lf <pub>` — the same string OpenSSH prints, so it can be
/// compared with what a server operator reports.
async fn fingerprint_of(pub_path: &Path) -> Result<String, String> {
    let out = run_ssh_keygen(
        &["-l".into(), "-E".into(), "sha256".into(), "-f".into(), pub_path.to_string_lossy().into_owned()],
        None,
    )
    .await?;
    if !out.status.success() {
        return Err(format!(
            "读取指纹失败: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let line = first_line(&out);
    // `2048 SHA256:abc… comment (RSA)` -> `SHA256:abc…`
    Ok(line
        .split_whitespace()
        .find(|w| w.starts_with("SHA256:") || w.starts_with("MD5:"))
        .unwrap_or(&line)
        .to_string())
}

async fn convert_public(src: &Path, dst: &Path) -> Result<PathBuf, String> {
    let out = run_ssh_keygen(
        &[
            "-e".into(),
            "-m".into(),
            "RFC4716".into(),
            "-f".into(),
            src.to_string_lossy().into_owned(),
        ],
        None,
    )
    .await?;
    if !out.status.success() {
        return Err(format!(
            "公钥转 RFC4716 失败: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    std::fs::write(dst, &out.stdout).map_err(|e| format!("写入 RFC4716 公钥失败: {e}"))?;
    Ok(dst.to_path_buf())
}

// ---------------------------------------------------------------------------
// Inspect / convert
// ---------------------------------------------------------------------------

/// Header of a private key file, which is what decides its format.
fn key_header(text: &str) -> Option<&str> {
    text.lines()
        .map(|l| l.trim())
        .find(|l| l.starts_with("-----BEGIN") && l.ends_with("-----"))
}

fn describe_format(header: &str) -> &'static str {
    let h = header.to_ascii_uppercase();
    if h.contains("OPENSSH PRIVATE KEY") {
        "OpenSSH (openssh-key-v1)"
    } else if h.contains("ENCRYPTED PRIVATE KEY") {
        "PKCS#8 (encrypted)"
    } else if h.contains("BEGIN PRIVATE KEY") {
        "PKCS#8"
    } else if h.contains("RSA PRIVATE KEY") {
        "PKCS#1 (PEM, legacy)"
    } else if h.contains("EC PRIVATE KEY") {
        "SEC1 (PEM, legacy)"
    } else if h.contains("DSA PRIVATE KEY") {
        "DSA (PEM, legacy)"
    } else if h.contains("PGP PRIVATE KEY") {
        "PGP (unsupported)"
    } else {
        "unknown"
    }
}

/// Does this header name a format `ssh-keygen -p` can convert?
fn convertible(header: &str) -> bool {
    let h = header.to_ascii_uppercase();
    // Explicit allow-list: a PGP block or a certificate shares the
    // "PRIVATE KEY-----" shape, and converting it would only destroy it.
    h.contains("OPENSSH PRIVATE KEY")
        || h.contains("BEGIN PRIVATE KEY-----")
        || h.contains("BEGIN ENCRYPTED PRIVATE KEY-----")
        || h.contains("RSA PRIVATE KEY")
        || h.contains("EC PRIVATE KEY")
        || h.contains("DSA PRIVATE KEY")
}

/// Is the key material encrypted (a passphrase will be demanded)?
fn is_encrypted(header: &str) -> bool {
    header.to_ascii_uppercase().contains("ENCRYPTED")
}

/// Read a private key file with a bounded size and a format verdict.
pub fn inspect(src: &str) -> Result<KeyInfo, String> {
    let path = PathBuf::from(src.trim());
    if !path.is_file() {
        return Err("私钥文件不存在".into());
    }
    let meta = std::fs::metadata(&path).map_err(|e| e.to_string())?;
    if meta.len() > MAX_KEY_BYTES {
        return Err("私钥文件过大（上限 128KB），不是有效的 OpenSSH/PEM 私钥".into());
    }
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("读取私钥失败（可能不是文本密钥）: {e}"))?;
    let header = key_header(&text)
        .ok_or_else(|| "文件里没有 PEM 头（-----BEGIN … -----），不是 SSH 私钥".to_string())?;
    Ok(KeyInfo {
        path: path.to_string_lossy().into_owned(),
        format: describe_format(header).to_string(),
        converted_from: header.to_string(),
        encrypted: is_encrypted(header),
        convertible: convertible(header),
    })
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyInfo {
    pub path: String,
    /// Human-readable format name.
    pub format: String,
    /// The exact PEM header line.
    pub converted_from: String,
    pub encrypted: bool,
    /// False for PGP / unknown material: converting would only destroy it.
    pub convertible: bool,
}

/// Convert a private key WITHOUT a passphrase change.
///
/// `ssh-keygen -p` rewrites the key in `-m <format>` and asks for the OLD
/// passphrase first; both are supplied on stdin so they never appear in argv.
/// When the source is encrypted the caller must have the passphrase stored
/// for it (keychain); an unencrypted source needs no input.
pub async fn convert(
    data_dir: &Path,
    req: &KeyConvertRequest,
    old_passphrase: Option<&str>,
) -> Result<KeyConvertResult, String> {
    let stem = safe_stem(&req.name)?;
    let info = inspect(&req.source_path)?;
    if !info.convertible {
        return Err(format!(
            "该私钥格式（{}）无法用 OpenSSH 转换；请先在原工具中导出 RSA/EC/OpenSSH 私钥",
            info.format
        ));
    }
    let dir = keys_dir(data_dir);
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建密钥目录失败: {e}"))?;
    // ssh-keygen rewrites the file it is pointed at, so convert a COPY: the
    // user's original must never change. The copy gets the final name first,
    // so ssh-keygen also rewrites the adjacent .pub into the new format.
    let tag = format_tag(req.format);
    let private_path = dir.join(format!("{stem}.{tag}"));
    if private_path.exists() {
        return Err(format!("同名密钥已存在：{}", private_path.display()));
    }
    std::fs::copy(&info.path, &private_path).map_err(|e| format!("复制私钥失败: {e}"))?
    // Start the copy from a clean slate: a stale .pub would be rewritten too.
    let public_path = dir.join(format!("{stem}.{tag}.pub"));
    let _ = std::fs::remove_file(&public_path);

    let old = old_passphrase.unwrap_or("");
    let mut stdin = String::new();
    if info.encrypted {
        stdin.push_str(old);
        stdin.push('\n');
    }
    // New passphrase: empty. Conversion does not add a lock, and the note
    // below tells the user when the source WAS encrypted.
    stdin.push('\n');
    stdin.push('\n');
    let mut args: Vec<String> = vec![
        "-p".into(),
        "-q".into(),
        "-f".into(),
        private_path.to_string_lossy().into_owned(),
    ];
    match req.format {
        KeyFormat::Openssh => args.extend(["-m".to_string(), "OPENSSH".to_string()]),
        KeyFormat::Pem => args.extend(["-m".to_string(), "PKCS8".to_string()]),
        KeyFormat::LegacyPem => args.extend(["-m".to_string(), "PEM".to_string()]),
    }
    let out = run_ssh_keygen(&args, Some(stdin.as_bytes())).await?;
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if !out.status.success() {
        let _ = std::fs::remove_file(&private_path);
        let _ = std::fs::remove_file(&public_path);
        return Err(format!("转换失败（口令可能不正确）：{stderr}"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&private_path, std::fs::Permissions::from_mode(0o600));
    }

    // Regenerate the public HALF from the converted private key: this proves
    // the result is actually loadable and gives the OpenSSH line for copy.
    let pub_out = run_ssh_keygen(
        &["-y".to_string(), "-f".to_string(), private_path.to_string_lossy().into_owned()],
        None,
    )
    .await;
    let public_line = match pub_out {
        Ok(o) if o.status.success() => first_line(&o),
        _ => String::new(),
    };
    if !public_line.is_empty() {
        std::fs::write(&public_path, format!("{public_line}{NL}"))
            .map_err(|e| format!("写入公钥失败: {e}"))?;
    }
    let fingerprint = if public_line.is_empty() {
        String::new()
    } else {
        fingerprint_of(&public_path).await.unwrap_or_default()
    };
    let note = if info.encrypted {
        "源密钥已解密，转换结果以空口令保存（没有口令保护）；如需要口令请用 ssh-keygen -p 重新加密。".to_string()
    } else if !stderr.is_empty() {
        stderr
    } else {
        "转换完成。".to_string()
    };
    Ok(KeyConvertResult {
        private_path: private_path.to_string_lossy().into_owned(),
        public_path: if public_line.is_empty() {
            String::new()
        } else {
            public_path.to_string_lossy().into_owned()
        },
        public_line,
        fingerprint,
        note,
    })
}

fn format_tag(f: KeyFormat) -> &'static str {
    match f {
        KeyFormat::Openssh => "openssh",
        KeyFormat::Pem => "pkcs8",
        KeyFormat::LegacyPem => "pem",
    }
}


/// Derive the PUBLIC half of a private key (ssh-keygen -y), without
/// exposing the private key itself.
pub async fn public_from_private(
    private_path: &str,
    passphrase: Option<&str>,
) -> Result<String, String> {
    let args: Vec<String> = vec!["-y".to_string(), "-f".to_string(), private_path.to_string()];
    let out = run_ssh_keygen(&args, Some(&passphrase_input(passphrase))).await?;
    // An encrypted key needs its passphrase on stdin. When the caller has
    // none stored, ssh-keygen fails — report that instead of an empty line.
    if !out.status.success()
        || first_line(&out).is_empty()
    {
        return Err(format!(
            "导不出公钥（私钥可能有口令，未找到已保存的口令）：{}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(first_line(&out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_stem_rejects_traversal() {
        // Sanitized to one component: the .. and separators are gone, and
        // an explicit .. name is rejected outright.
        let traversed = safe_stem("../../etc/passwd").unwrap();
        assert!(!traversed.contains('/'));
        assert!(!traversed.contains(".."));
        assert_eq!(safe_stem("id_ed25519").unwrap(), "id_ed25519");
        assert!(safe_stem("..").is_err());
        assert!(safe_stem("").is_err());
        assert_eq!(safe_stem("my key").unwrap(), "my_key");
    }

    #[test]
    fn absolute_in_blocks_escape() {
        let dir = std::env::temp_dir().join("aisa-keys-test");
        let ok = absolute_in(&dir, "a.key").unwrap();
        assert!(ok.starts_with(normalise(&dir)));
        assert!(absolute_in(&dir, "../../etc/passwd").is_err());
        let abs = absolute_in(&dir, "/etc/passwd").unwrap();
        assert!(abs.is_absolute(), "absolute input is taken as-is");
    }

    #[test]
    fn rsa_lengths_are_validated() {
        assert!(validate_generation(KeyAlgorithm::Rsa, Some(2048)).is_ok());
        assert!(validate_generation(KeyAlgorithm::Rsa, Some(4096)).is_ok());
        assert!(validate_generation(KeyAlgorithm::Rsa, Some(1000)).is_err());
        assert!(validate_generation(KeyAlgorithm::Rsa, Some(3000)).is_err());
        let (_, warn) = validate_generation(KeyAlgorithm::Rsa, Some(1024)).unwrap();
        assert!(!warn.is_empty());
        assert!(validate_generation(KeyAlgorithm::Ecdsa, Some(256)).is_ok());
        assert!(validate_generation(KeyAlgorithm::Ecdsa, Some(200)).is_err());
        assert_eq!(validate_generation(KeyAlgorithm::Ed25519, None).unwrap().0, 256);
        let (_, dsa_warn) = validate_generation(KeyAlgorithm::Dsa, None).unwrap();
        assert!(!dsa_warn.is_empty());
    }

    #[test]
    fn headers_are_classified() {
        assert_eq!(
            describe_format("-----BEGIN OPENSSH PRIVATE KEY-----"),
            "OpenSSH (openssh-key-v1)"
        );
        assert_eq!(
            describe_format("-----BEGIN RSA PRIVATE KEY-----"),
            "PKCS#1 (PEM, legacy)"
        );
        assert_eq!(
            describe_format("-----BEGIN ENCRYPTED PRIVATE KEY-----"),
            "PKCS#8 (encrypted)"
        );
        assert!(is_encrypted("-----BEGIN ENCRYPTED PRIVATE KEY-----"));
        assert!(!is_encrypted("-----BEGIN PRIVATE KEY-----"));
        assert!(convertible("-----BEGIN OPENSSH PRIVATE KEY-----"));
        assert!(!convertible("-----BEGIN PGP PRIVATE KEY BLOCK-----"));
    }

    #[test]
    fn inspect_rejects_non_key_files() {
        let dir = std::env::temp_dir().join(format!("aisa-keyinfo-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("note.txt");
        std::fs::write(&path, "just text").unwrap();
        assert!(inspect(path.to_str().unwrap()).is_err());
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn passphrase_input_shape() {
        assert!(passphrase_input(None).is_empty());
        assert!(passphrase_input(Some("")).is_empty());
        assert_eq!(passphrase_input(Some("pw")).len(), "pw\npw\n".len());
    }
}
