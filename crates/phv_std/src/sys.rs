//! Dates, cryptography, encoding, files and environment variables.

use crate::dates::{self, format_date, Civil, Moment, Zone};
use crate::safefs::{self, DirGuard, FsError};
use crate::{int, s};
use hmac::{Hmac, Mac};
use phv_vm::{BuiltinFn, Key, Value, Vm, VmError};
use sha2::{Digest, Sha256, Sha384, Sha512};
use std::ffi::OsString;
use std::fmt::Write;
use std::io::{Read, Write as _};
use std::path::{Component, Path};

// ----- dates ----------------------------------------------------------------

/// PHP `date()` formatting.
/// A date format letter writes at most about 40 bytes (`r`, `c`): reserved first.
pub(crate) fn reserve_date(vm: &Vm, fmt: &str) -> Result<(), VmError> {
    vm.reserve(fmt.len().saturating_mul(40))
}

fn local_at(ts: i64) -> Option<Moment> {
    Moment::at(ts, 0, &Zone::Local)
}

/// `now`, `today`, `tomorrow`, `yesterday`, RFC 3339, or a date with an
/// optional time (`2026-11-05 10:00`) in the system's zone.
fn strtotime(text: &str) -> Option<i64> {
    let t = text.trim();
    let now = Moment::now(&Zone::Local);
    let today = || Civil::date(now.civil.year as i64, now.civil.month, now.civil.day);
    let local = match t {
        "now" => return Some(now.ts),
        "today" => today()?,
        "tomorrow" => today()?.add_days(1)?,
        "yesterday" => today()?.add_days(-1)?,
        _ => {
            if let Some(utc) = dates::parse_rfc3339(t) {
                return Some(utc.secs());
            }
            let formats = ["%Y-%m-%d %H:%M:%S", "%Y-%m-%dT%H:%M:%S", "%Y-%m-%d %H:%M", "%Y-%m-%dT%H:%M"];
            match formats.iter().find_map(|f| dates::parse_datetime(t, f)) {
                Some(d) => d,
                None => dates::parse_date(t, "%Y-%m-%d")?,
            }
        }
    };
    Zone::Local.resolve(&local).earliest()
}

// ----- crypto -----------------------------------------------------------------

/// SHA-256 of `data` as lowercase hex.
pub fn sha256_hex(data: &[u8]) -> String {
    hex(&Sha256::digest(data))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn digest(vm: &Vm, algo: &str, data: &[u8]) -> Result<String, VmError> {
    Ok(match algo.to_ascii_lowercase().as_str() {
        "sha256" => hex(&Sha256::digest(data)),
        "sha384" => hex(&Sha384::digest(data)),
        "sha512" => hex(&Sha512::digest(data)),
        other => {
            return Err(vm
                .throw("ValueError", format!("unsupported hash algorithm \"{other}\" (use sha256, sha384 or sha512)")))
        }
    })
}

fn hmac(vm: &Vm, algo: &str, data: &[u8], key: &[u8]) -> Result<String, VmError> {
    macro_rules! run {
        ($t:ty) => {{
            let mut m = <Hmac<$t> as Mac>::new_from_slice(key).expect("HMAC accepts any key length");
            m.update(data);
            hex(&m.finalize().into_bytes())
        }};
    }
    Ok(match algo.to_ascii_lowercase().as_str() {
        "sha256" => run!(Sha256),
        "sha384" => run!(Sha384),
        "sha512" => run!(Sha512),
        other => return Err(vm.throw("ValueError", format!("unsupported HMAC algorithm \"{other}\""))),
    })
}

/// Compares in time that depends only on the lengths.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn random_u64() -> u64 {
    let mut b = [0u8; 8];
    getrandom::fill(&mut b).expect("operating system random number generator failed");
    u64::from_le_bytes(b)
}

fn password_hash(password: &str) -> String {
    use argon2::password_hash::{PasswordHasher, SaltString};
    let mut salt = [0u8; 16];
    getrandom::fill(&mut salt).expect("operating system random number generator failed");
    let salt = SaltString::encode_b64(&salt).expect("valid salt");
    argon2::Argon2::default().hash_password(password.as_bytes(), &salt).expect("argon2 hashing").to_string()
}

fn password_verify(password: &str, hash: &str) -> bool {
    use argon2::password_hash::{PasswordHash, PasswordVerifier};
    let Ok(h) = PasswordHash::new(hash) else { return false };
    // The cost comes from the stored hash; refuse values that would let a
    // planted hash use gigabytes of memory or minutes of CPU. The caps are
    // checked on the parameters argon2 will use (it takes the last of a
    // repeated name, so `m=19456,…,m=4294967295` must not pass on its first
    // `m`), and a hash that names a parameter twice, or one argon2 does not
    // know, is refused outright.
    if !argon2_params_allowed(&h) {
        return false;
    }
    argon2::Argon2::default().verify_password(password.as_bytes(), &h).is_ok()
}

/// Whether a stored Argon2 hash's parameters are ones `password_verify` runs:
/// each name once, only `m`, `t`, `p`, `keyid` and `data`, and the cost that
/// argon2 itself reads from them within the caps.
fn argon2_params_allowed(h: &argon2::password_hash::PasswordHash<'_>) -> bool {
    let mut seen: Vec<&str> = Vec::new();
    for (name, _) in h.params.iter() {
        let name = name.as_str();
        if !matches!(name, "m" | "t" | "p" | "keyid" | "data") || seen.contains(&name) {
            return false;
        }
        seen.push(name);
    }
    let Ok(params) = argon2::Params::try_from(h) else { return false };
    params.m_cost() <= 64 * 1024 && params.t_cost() <= 8 && params.p_cost() <= 4
}

// ----- files and environment ------------------------------------------------

fn permission_error(vm: &Vm, msg: String) -> VmError {
    vm.throw("PermissionError", msg)
}

/// Resolves a project-relative path, checking `[permissions]` in phv.toml
/// and refusing `..` and absolute paths. The directory that holds the file is
/// opened without following links (see `safefs`) and returned with the file
/// name; the guard keeps it pinned while the file is used.
/// A guard on the directory `rel` itself (inside an allowed directory, no links on the way).
fn resolve_dir(vm: &Vm, rel: &str, write: bool) -> Result<DirGuard, VmError> {
    let trimmed = rel.trim_end_matches(['/', '\\']);
    // The guard of a name inside it is the directory's own.
    resolve_path(vm, &format!("{trimmed}/x"), write).map(|(dir, _)| dir)
}

/// How many components of `rel` the allowed directory it is in has (0 if none).
fn allowed_depth(vm: &Vm, rel: &str, write: bool) -> usize {
    let perms = &vm.host.permissions;
    let p = Path::new(rel);
    let allowed: Vec<&String> =
        if write { perms.write.iter().collect() } else { perms.read.iter().chain(perms.write.iter()).collect() };
    allowed.iter().find(|d| p.starts_with(Path::new(d.trim_end_matches('/')))).map_or(0, |d| {
        Path::new(d.trim_end_matches('/')).components().filter(|c| matches!(c, Component::Normal(_))).count()
    })
}

pub fn resolve_path(vm: &Vm, rel: &str, write: bool) -> Result<(DirGuard, OsString), VmError> {
    let p = Path::new(rel);
    // `Path` drops a trailing `/`, `/.` or `\`, so `x.phv/` would name `x.phv`.
    let trailing = rel.ends_with(['/', '\\']) || rel.ends_with("/.") || rel.ends_with("\\.");
    let simple = !rel.is_empty()
        && !trailing
        && !rel.contains('\0')
        && !p.is_absolute()
        && p.components().all(|c| matches!(c, Component::Normal(_) | Component::CurDir));
    if !simple {
        return Err(permission_error(vm, format!("\"{rel}\" must be a path relative to the project without `..`")));
    }
    let perms = &vm.host.permissions;
    let allowed: Vec<&String> =
        if write { perms.write.iter().collect() } else { perms.read.iter().chain(perms.write.iter()).collect() };
    let kind = if write { "write" } else { "read" };
    let Some(dir) = allowed.iter().find(|d| p.starts_with(Path::new(d.trim_end_matches('/')))) else {
        let msg = if p.components().count() > 1 {
            let first = p.components().next().map(|c| c.as_os_str().to_string_lossy().into_owned()).unwrap_or_default();
            format!("{kind} access to \"{rel}\" is not allowed; add \"{first}/\" to [permissions].{kind} in phv.toml")
        } else {
            format!("{kind} access to \"{rel}\" is not allowed; keep files in a directory listed in [permissions].{kind} in phv.toml (e.g. \"data/\")")
        };
        return Err(permission_error(vm, msg));
    };
    let dir = dir.trim_end_matches('/');
    let inner = p.strip_prefix(dir).unwrap_or(p);
    let base = vm.host.root.join(dir);
    let (guard, name) = safefs::open_parent(&base, inner).map_err(|e| fs_error(vm, rel, dir, e))?;
    // Checked on the final name every write goes to (file_put_contents,
    // unlink, saveTo, Database::open), after the path is normalized.
    if write && is_source_name(&name.to_string_lossy()) {
        return Err(permission_error(vm, format!("scripts cannot write or delete PHV source files (\"{rel}\")")));
    }
    Ok((guard, name))
}

fn is_source_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower.ends_with(".phv") || lower.ends_with(".phv.html")
}

/// Turns a `safefs` refusal into the exception a script sees.
pub fn fs_error(vm: &Vm, rel: &str, dir: &str, e: FsError) -> VmError {
    match e {
        FsError::Link => permission_error(vm, format!("\"{rel}\" goes through a link; links are not followed")),
        FsError::HardLink => {
            permission_error(vm, format!("\"{rel}\" has several hard links; only files with one link can be used"))
        }
        FsError::NotFile => vm.throw("RuntimeException", format!("\"{rel}\" is not a regular file")),
        FsError::NoDir if dir.is_empty() => {
            vm.throw("RuntimeException", format!("directory of \"{rel}\" does not exist"))
        }
        FsError::NoDir => {
            vm.throw("RuntimeException", format!("directory of \"{rel}\" does not exist (or \"{dir}\" is missing)"))
        }
        FsError::BadName => permission_error(
            vm,
            format!("\"{rel}\" is not a safe file name (no `:`, trailing dots or spaces, or device names like CON)"),
        ),
        FsError::Shared => permission_error(
            vm,
            format!("\"{dir}/\" is writable by other users; remove that permission (chmod o-w) before using it"),
        ),
        FsError::Io(e) => vm.throw("RuntimeException", format!("cannot access \"{rel}\": {}", e.kind())),
    }
}

fn env_allowed(vm: &Vm, name: &str) -> bool {
    let p = &vm.host.permissions;
    // In any case: Windows reads `APP_secret` as `APP_SECRET` (found by the 1.1 audit).
    if p.hidden_env.iter().any(|h| h.eq_ignore_ascii_case(name)) {
        return false;
    }
    p.env.iter().any(|pat| match pat.strip_suffix('*') {
        Some(prefix) => name.starts_with(prefix),
        None => pat == name,
    })
}

/// The Content-Type `response()->file()` sends when none is given. Types a
/// browser could run as a page (HTML, SVG, XML) are sent as downloads.
fn file_type(path: &str) -> &'static str {
    let ext = path.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "pdf" => "application/pdf",
        "mp3" => "audio/mpeg",
        "ogg" => "audio/ogg",
        "wav" => "audio/wav",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "txt" => "text/plain; charset=utf-8",
        "csv" => "text/csv; charset=utf-8",
        "json" => "application/json",
        _ => "application/octet-stream",
    }
}

fn io_error(vm: &Vm, what: &str, path: &str, e: std::io::Error) -> VmError {
    vm.throw("RuntimeException", format!("{what} \"{path}\": {}", e.kind()))
}

pub fn lookup(name: &str) -> Option<BuiltinFn> {
    let f: BuiltinFn = match name {
        "date" => |vm, a| {
            reserve_date(vm, s(&a[0]))?;
            Ok(Value::str(format_date(s(&a[0]), &Moment::now(&Zone::Local))))
        },
        "date_ts" => |vm, a| match local_at(int(&a[1])) {
            Some(t) => {
                reserve_date(vm, s(&a[0]))?;
                Ok(Value::str(format_date(s(&a[0]), &t)))
            }
            None => Err(vm.throw("ValueError", "timestamp out of range")),
        },
        "gmdate" => |vm, a| {
            reserve_date(vm, s(&a[0]))?;
            Ok(Value::str(format_date(s(&a[0]), &Moment::now(&Zone::Utc))))
        },
        "gmdate_ts" => |vm, a| match Moment::at(int(&a[1]), 0, &Zone::Utc) {
            Some(t) => {
                reserve_date(vm, s(&a[0]))?;
                Ok(Value::str(format_date(s(&a[0]), &t)))
            }
            None => Err(vm.throw("ValueError", "timestamp out of range")),
        },
        "mktime" => |vm, a| {
            let n: Vec<i64> = a.iter().map(int).collect();
            // Out-of-range parts are an error, not silently wrapped (`as` would wrap).
            let u = |i: usize| u32::try_from(n[i]).ok();
            let d = u(3)
                .zip(u(4))
                .and_then(|(m, day)| Civil::new(i32::try_from(n[5]).ok()? as i64, m, day, u(0)?, u(1)?, u(2)?))
                .and_then(|d| Zone::Local.resolve(&d).earliest());
            d.map(Value::Int).ok_or_else(|| vm.throw("ValueError", "invalid date"))
        },
        "checkdate" => |_, a| {
            let part = |i: usize| u32::try_from(int(&a[i])).ok();
            let ok = i32::try_from(int(&a[2]))
                .ok()
                .zip(part(0).zip(part(1)))
                .is_some_and(|(y, (m, d))| dates::valid_date(y as i64, m, d));
            Ok(Value::Bool(ok))
        },
        "strtotime" => |_, a| Ok(strtotime(s(&a[0])).map(Value::Int).unwrap_or(Value::Null)),
        "random_int" => |vm, a| {
            let (lo, hi) = (int(&a[0]), int(&a[1]));
            if lo > hi {
                return Err(vm.throw("ValueError", "random_int(): min must not be greater than max"));
            }
            let span = (hi as i128 - lo as i128 + 1) as u128;
            // Rejection sampling avoids modulo bias.
            let limit = u64::MAX as u128 - (u64::MAX as u128 + 1) % span;
            loop {
                let r = random_u64() as u128;
                if r <= limit {
                    return Ok(Value::Int((lo as i128 + (r % span) as i128) as i64));
                }
            }
        },
        "random_token" => |_, _| Ok(Value::str(crate::web::random_hex(32))),
        "random_token_n" => |vm, a| {
            let n = int(&a[0]);
            if !(1..=1024).contains(&n) {
                return Err(vm.throw("ValueError", "random_token(): length must be between 1 and 1024 bytes"));
            }
            Ok(Value::str(crate::web::random_hex(n as usize)))
        },
        "hash" => |vm, a| digest(vm, s(&a[0]), s(&a[1]).as_bytes()).map(Value::str),
        "hash_hmac" => |vm, a| hmac(vm, s(&a[0]), s(&a[1]).as_bytes(), s(&a[2]).as_bytes()).map(Value::str),
        "hash_equals" => |_, a| Ok(Value::Bool(constant_time_eq(s(&a[0]).as_bytes(), s(&a[1]).as_bytes()))),
        "password_hash" => |_, a| Ok(Value::str(password_hash(s(&a[0])))),
        "password_verify" => |_, a| Ok(Value::Bool(password_verify(s(&a[0]), s(&a[1])))),
        "base64_encode" => |_, a| {
            use base64::Engine;
            Ok(Value::str(base64::engine::general_purpose::STANDARD.encode(s(&a[0]))))
        },
        "base64_decode" => |_, a| {
            use base64::Engine;
            let bytes = base64::engine::general_purpose::STANDARD.decode(s(&a[0]).trim()).ok();
            Ok(bytes.and_then(|b| String::from_utf8(b).ok()).map(Value::str).unwrap_or(Value::Null))
        },
        "urlencode" => |vm, a| {
            vm.reserve(s(&a[0]).len().saturating_mul(3))?;
            Ok(Value::str(form_encode(s(&a[0]))))
        },
        "rawurlencode" => |vm, a| {
            const SET: &percent_encoding::AsciiSet =
                &percent_encoding::NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.').remove(b'~');
            // Each byte may become `%XX`: accounted before it is built.
            vm.reserve(s(&a[0]).len().saturating_mul(3))?;
            Ok(Value::str(percent_encoding::utf8_percent_encode(s(&a[0]), SET).to_string()))
        },
        "urldecode" => |_, a| {
            let t = s(&a[0]).replace('+', " ");
            Ok(Value::str(percent_encoding::percent_decode_str(&t).decode_utf8_lossy().into_owned()))
        },
        "http_build_query" => |vm, a| {
            let Value::Map(m) = &a[0] else { return Ok(Value::str("")) };
            // Keys and values may grow three times (`%XX`), plus `=` and `&`.
            let size = m.iter().fold(0usize, |n, (k, v)| {
                let k = match k {
                    Key::Str(s) => s.len(),
                    Key::Int(_) => 20,
                };
                let v = match v {
                    Value::Str(s) | Value::Html(s) => s.len(),
                    _ => 24,
                };
                n.saturating_add(k.saturating_add(v).saturating_mul(3)).saturating_add(2)
            });
            vm.reserve(size)?;
            let parts: Vec<String> = m
                .iter()
                .map(|(k, v)| {
                    let k = match k {
                        Key::Str(s) => s.to_string(),
                        Key::Int(i) => i.to_string(),
                    };
                    format!("{}={}", form_encode(&k), form_encode(&v.to_display_string()))
                })
                .collect();
            Ok(Value::str(parts.join("&")))
        },
        "file_get_contents" => |vm, a| {
            let rel = s(&a[0]).to_string();
            let (dir, name) = resolve_path(vm, &rel, false)?;
            let mut f = dir.open(&name, false).map_err(|e| fs_error(vm, &rel, "", e))?;
            let size = f.metadata().map(|m| m.len()).unwrap_or(0);
            vm.reserve(size as usize)?;
            let mut bytes = Vec::with_capacity(size as usize);
            f.read_to_end(&mut bytes).map_err(|e| io_error(vm, "cannot read", &rel, e))?;
            String::from_utf8(bytes)
                .map(Value::str)
                .map_err(|_| vm.throw("ValueError", format!("\"{rel}\" is not UTF-8 text")))
        },
        "__resp_file" => |vm, a| {
            crate::web::unsent(vm, "the response")?;
            let rel = s(&a[0]).to_string();
            let ct = match s(&a[1]) {
                "" => file_type(&rel).to_string(),
                given => given.to_string(),
            };
            crate::check_header(vm, "Content-Type", &ct)?;
            let (dir, name) = resolve_path(vm, &rel, false)?;
            let f = dir.open(&name, false).map_err(|e| fs_error(vm, &rel, "", e))?;
            if !f.metadata().is_ok_and(|m| m.is_file()) {
                return Err(vm.throw("ValueError", format!("\"{rel}\" is not a file")));
            }
            crate::set_body_type(vm, &ct)?;
            // Sent from this open handle, so the file is not read into memory.
            vm.http.body_file = Some(std::sync::Arc::new(f));
            // The last of response()->file() and an image's send() is sent.
            vm.http.body_bytes = None;
            Ok(Value::Null)
        },
        "file_put_contents" => |vm, a| {
            let rel = s(&a[0]).to_string();
            let (dir, name) = resolve_path(vm, &rel, true)?;
            let mut f = dir.open(&name, true).map_err(|e| fs_error(vm, &rel, "", e))?;
            f.write_all(s(&a[1]).as_bytes()).map_err(|e| io_error(vm, "cannot write", &rel, e))?;
            Ok(Value::Null)
        },
        "file_exists" => |vm, a| {
            let rel = s(&a[0]).to_string();
            let (dir, name) = resolve_path(vm, &rel, false)?;
            match dir.exists(&name) {
                Ok(b) => Ok(Value::Bool(b)),
                Err(e) => Err(fs_error(vm, &rel, "", e)),
            }
        },
        "unlink" => |vm, a| {
            let rel = s(&a[0]).to_string();
            let (dir, name) = resolve_path(vm, &rel, true)?;
            // Idle SQLite connections keep the file open (see `db`).
            crate::db::release(&dir, &name);
            dir.remove(&name).map_err(|e| match e {
                FsError::Io(e) => io_error(vm, "cannot delete", &rel, e),
                e => fs_error(vm, &rel, "", e),
            })?;
            Ok(Value::Null)
        },
        "file_append" => |vm, a| {
            let rel = s(&a[0]).to_string();
            let (dir, name) = resolve_path(vm, &rel, true)?;
            let mut f = dir.open_append(&name).map_err(|e| fs_error(vm, &rel, "", e))?;
            f.write_all(s(&a[1]).as_bytes()).map_err(|e| io_error(vm, "cannot write", &rel, e))?;
            Ok(Value::Null)
        },
        "filesize" => |vm, a| {
            let rel = s(&a[0]).to_string();
            let (dir, name) = resolve_path(vm, &rel, false)?;
            let f = dir.open(&name, false).map_err(|e| fs_error(vm, &rel, "", e))?;
            let len = f.metadata().map_err(|e| io_error(vm, "cannot read", &rel, e))?.len();
            Ok(Value::Int(len.min(i64::MAX as u64) as i64))
        },
        "filemtime" => |vm, a| {
            let rel = s(&a[0]).to_string();
            let (dir, name) = resolve_path(vm, &rel, false)?;
            let f = dir.open(&name, false).map_err(|e| fs_error(vm, &rel, "", e))?;
            let t = f.metadata().and_then(|m| m.modified()).map_err(|e| io_error(vm, "cannot read", &rel, e))?;
            Ok(Value::Int(t.duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)))
        },
        "is_dir" => |vm, a| {
            let rel = s(&a[0]).to_string();
            // A directory is one a guard can be opened on (no links on the way).
            Ok(Value::Bool(resolve_dir(vm, &rel, false).is_ok()))
        },
        "scandir" => |vm, a| {
            let rel = s(&a[0]).to_string();
            let dir = resolve_dir(vm, &rel, false)?;
            let names = dir.entries().map_err(|e| fs_error(vm, &rel, "", e))?;
            Ok(Value::list(names.into_iter().map(Value::str).collect()))
        },
        "mkdir" => |vm, a| {
            let rel = s(&a[0]).trim_end_matches(['/', '\\']).to_string();
            // Each missing directory below the allowed one is created in turn (like `mkdir -p`).
            let parts: Vec<&str> = rel.split(['/', '\\']).filter(|p| !p.is_empty() && *p != ".").collect();
            // `./data/x` is `data/x` here as everywhere else.
            let allowed = allowed_depth(vm, &parts.join("/"), true);
            for i in (allowed + 1)..=parts.len() {
                let prefix = parts[..i].join("/");
                let (dir, name) = resolve_path(vm, &prefix, true)?;
                dir.make_dir(&name).map_err(|e| fs_error(vm, &prefix, "", e))?;
            }
            Ok(Value::Null)
        },
        "copy" => |vm, a| {
            let (from, to) = (s(&a[0]).to_string(), s(&a[1]).to_string());
            let (fdir, fname) = resolve_path(vm, &from, false)?;
            let mut src = fdir.open(&fname, false).map_err(|e| fs_error(vm, &from, "", e))?;
            let size = src.metadata().map(|m| m.len()).unwrap_or(0);
            vm.reserve(size as usize)?;
            let mut bytes = Vec::with_capacity(size as usize);
            src.read_to_end(&mut bytes).map_err(|e| io_error(vm, "cannot read", &from, e))?;
            let (tdir, tname) = resolve_path(vm, &to, true)?;
            let mut dst = tdir.open(&tname, true).map_err(|e| fs_error(vm, &to, "", e))?;
            dst.write_all(&bytes).map_err(|e| io_error(vm, "cannot write", &to, e))?;
            Ok(Value::Null)
        },
        "rename" => |vm, a| {
            let (from, to) = (s(&a[0]).to_string(), s(&a[1]).to_string());
            let (fdir, fname) = resolve_path(vm, &from, true)?;
            let (tdir, tname) = resolve_path(vm, &to, true)?;
            crate::db::release(&fdir, &fname);
            crate::db::release(&tdir, &tname);
            fdir.rename_to(&fname, &tdir, &tname).map_err(|e| match e {
                FsError::Io(e) => io_error(vm, "cannot rename", &from, e),
                // The check that failed may be of either name.
                e => fs_error(vm, &format!("{from}\" or \"{to}"), "", e),
            })?;
            Ok(Value::Null)
        },
        "getenv" => |vm, a| {
            let name = s(&a[0]);
            if !env_allowed(vm, name) {
                return Err(permission_error(
                    vm,
                    format!("reading the environment variable \"{name}\" is not allowed; add it to [permissions].env in phv.toml"),
                ));
            }
            Ok(std::env::var(name).map(Value::str).unwrap_or(Value::Null))
        },
        _ => return None,
    };
    Some(f)
}

fn form_encode(t: &str) -> String {
    form_urlencoded_byte_serialize(t)
}

fn form_urlencoded_byte_serialize(t: &str) -> String {
    let mut out = String::new();
    for b in t.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'*' => out.push(b as char),
            b' ' => out.push('+'),
            _ => {
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_and_passwords() {
        assert_eq!(hex(&Sha256::digest(b"abc")), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        let h = password_hash("secret");
        assert!(h.starts_with("$argon2id$"));
        assert!(password_verify("secret", &h));
        assert!(!password_verify("wrong", &h));
        assert!(!password_verify("secret", "not a hash"));
        assert!(constant_time_eq(b"abc", b"abc") && !constant_time_eq(b"abc", b"abd"));
    }

    /// A stored hash whose cost parameters are repeated: argon2 uses the last
    /// value, so a first value within the caps must not let a huge last one
    /// run (it aborted the process on a 4 TiB allocation, R22-2).
    #[test]
    fn password_verify_refuses_repeated_or_unknown_argon2_parameters() {
        let good = password_hash("secret");
        assert!(password_verify("secret", &good));
        let rest = good.strip_prefix("$argon2id$v=19$m=19456,t=2,p=1").expect("default parameters");
        for params in [
            "m=19456,t=2,p=1,m=4294967295",
            "m=19456,t=2,p=1,t=4294967295",
            "m=19456,t=2,p=1,p=255",
            "m=19456,m=19456,t=2,p=1",
            "m=19456,t=2,p=1,x=1",
            "m=65537,t=2,p=1",
            "m=19456,t=9,p=1",
            "m=19456,t=2,p=5",
        ] {
            let planted = format!("$argon2id$v=19${params}{rest}");
            let start = std::time::Instant::now();
            assert!(!password_verify("secret", &planted), "{planted}");
            assert!(start.elapsed() < std::time::Duration::from_millis(50), "{planted} took {:?}", start.elapsed());
        }
        // Still accepted: the parameters in another order, and the caps themselves.
        assert!(password_verify("secret", &format!("$argon2id$v=19$p=1,t=2,m=19456{rest}")));
        let capped = format!("$argon2id$v=19$m=65536,t=8,p=4{rest}");
        assert!(argon2_params_allowed(&argon2::password_hash::PasswordHash::new(&capped).unwrap()));
    }

    #[test]
    fn encodes_queries() {
        assert_eq!(form_encode("a b&c=d/é"), "a+b%26c%3Dd%2F%C3%A9");
    }
}
