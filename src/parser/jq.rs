use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::time::timeout;

use crate::config::{FilterSource, JqEngine};
use crate::error::{Error, Result, truncate_utf8};
use crate::types::ParsedLocation;

const MAX_JQ_OUTPUT_BYTES: usize = 16 * 1024;
const MAX_JQ_STDERR_BYTES: usize = 64 * 1024;
const FILTER_VALIDATE_TIMEOUT: Duration = Duration::from_secs(2);
const MIN_JQ_VERSION: (u32, u32, u32) = (1, 8, 2);

pub async fn check_jq_version() -> Result<()> {
    let output = timeout(
        Duration::from_secs(2),
        Command::new("jq")
            .arg("--version")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .output(),
    )
    .await
    .map_err(|_| Error::Config("jq --version timed out".to_string()))?
    .map_err(|e| Error::Config(format!("cannot run jq: {e}")))?;
    if !output.status.success() {
        return Err(Error::Config(format!(
            "jq --version failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let version = text.trim().strip_prefix("jq-").unwrap_or(text.trim());
    let parts: Vec<u32> = version
        .split('.')
        .map(|p| p.parse::<u32>().unwrap_or(0))
        .collect();
    let found = (
        parts.first().copied().unwrap_or(0),
        parts.get(1).copied().unwrap_or(0),
        parts.get(2).copied().unwrap_or(0),
    );
    if found < MIN_JQ_VERSION {
        return Err(Error::Config(format!(
            "jq version {version} is too old; require >= {}.{}.{}",
            MIN_JQ_VERSION.0, MIN_JQ_VERSION.1, MIN_JQ_VERSION.2
        )));
    }
    Ok(())
}

pub async fn validate_filter(filter: &FilterSource) -> Result<()> {
    let empty_dir = EmptyJqDir::new()?;
    let mut cmd = jq_command(&empty_dir.path, filter, true);
    let mut child = cmd
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", "/nonexistent")
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| Error::Config(format!("cannot start jq: {e}")))?;
    let pid = child.id();
    let stderr = child.stderr.take();
    let fut = async {
        let stderr_task = async {
            match stderr {
                Some(r) => read_limited(r, MAX_JQ_STDERR_BYTES).await,
                None => Ok((Vec::new(), false)),
            }
        };
        let (status, stderr_res) = tokio::join!(child.wait(), stderr_task);
        (status, stderr_res)
    };
    match timeout(FILTER_VALIDATE_TIMEOUT, fut).await {
        Ok((Ok(status), Ok((err, _)))) => {
            let stderr = String::from_utf8_lossy(&err);
            if status.code() == Some(3) {
                Err(Error::Config(format!(
                    "invalid jq filter: {}",
                    truncate_stderr(stderr.trim())
                )))
            } else if status.success() || status.code() == Some(5) {
                Ok(())
            } else {
                Err(Error::Config(format!(
                    "jq filter validation failed with status {:?}: {}",
                    status.code(),
                    truncate_stderr(stderr.trim())
                )))
            }
        }
        Ok((Err(e), _)) => Err(Error::Config(format!("waiting for jq: {e}"))),
        Ok((_, Err(e))) => Err(Error::Config(format!("reading jq stderr: {e}"))),
        Err(_) => {
            kill_process_group(pid);
            let _ = child.start_kill();
            let _ = child.wait().await;
            Err(Error::Config(
                "jq filter validation timed out (filter may loop on null)".to_string(),
            ))
        }
    }
}

pub async fn parse(
    engine: JqEngine,
    filter: &FilterSource,
    input: &Value,
    timeout_ms_duration: Duration,
    default_accuracy: f64,
) -> Result<ParsedLocation> {
    match engine {
        JqEngine::Jq => parse_with_jq(filter, input, timeout_ms_duration, default_accuracy).await,
        JqEngine::Jaq => Err(Error::Unsupported(
            "jq_engine \"jaq\" is not implemented in this build".to_string(),
        )),
    }
}

async fn parse_with_jq(
    filter: &FilterSource,
    input: &Value,
    timeout_ms_duration: Duration,
    default_accuracy: f64,
) -> Result<ParsedLocation> {
    let empty_dir = EmptyJqDir::new()?;
    let mut cmd = jq_command(&empty_dir.path, filter, false);
    let mut child = cmd
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", "/nonexistent")
        .current_dir("/")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| Error::Config(format!("cannot start jq: {e}")))?;
    let pid = child.id();
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let input_bytes = input.to_string();

    let run = async {
        if let Some(mut stdin) = stdin {
            stdin.write_all(input_bytes.as_bytes()).await?;
        }
        let stdout_fut = async {
            match stdout {
                Some(r) => read_limited(r, MAX_JQ_OUTPUT_BYTES).await,
                None => Ok((Vec::new(), false)),
            }
        };
        let stderr_fut = async {
            match stderr {
                Some(r) => read_limited(r, MAX_JQ_STDERR_BYTES).await,
                None => Ok((Vec::new(), false)),
            }
        };
        let (out_res, err_res, status_res) = tokio::join!(stdout_fut, stderr_fut, child.wait());
        Ok::<_, std::io::Error>((out_res?, err_res?, status_res?))
    };

    let (stdout, stderr, status) = match timeout(timeout_ms_duration, run).await {
        Ok(Ok(result)) => result,
        Ok(Err(e)) => return Err(Error::Parse(format!("jq I/O error: {e}"))),
        Err(_) => {
            kill_process_group(pid);
            let _ = child.start_kill();
            let _ = child.wait().await;
            return Err(Error::Timeout(format!(
                "jq did not finish within {} ms",
                timeout_ms_duration.as_millis()
            )));
        }
    };
    let (stdout_bytes, stdout_exceeded) = stdout;
    let (stderr_bytes, _stderr_exceeded) = stderr;
    if status.code() == Some(3) {
        return Err(Error::Config(format!(
            "invalid jq filter: {}",
            truncate_stderr(&String::from_utf8_lossy(&stderr_bytes))
        )));
    }
    if stdout_exceeded {
        return Err(Error::OutputInvalid(format!(
            "jq output exceeds {MAX_JQ_OUTPUT_BYTES} bytes"
        )));
    }
    if !status.success() {
        let message = truncate_stderr(&String::from_utf8_lossy(&stderr_bytes));
        return Err(Error::Parse(format!(
            "jq exited with status {:?}: {message}",
            status.code()
        )));
    }
    if stdout_bytes.is_empty() {
        return Err(Error::Parse("jq produced no output".to_string()));
    }
    let value: Value = serde_json::from_slice(&stdout_bytes)
        .map_err(|e| Error::Parse(format!("jq output is not a single JSON value: {e}")))?;
    value_to_location(value, default_accuracy)
}

fn value_to_location(value: Value, default_accuracy: f64) -> Result<ParsedLocation> {
    let obj = value
        .as_object()
        .ok_or_else(|| Error::OutputInvalid("jq output must be a JSON object".to_string()))?;
    let latitude = obj
        .get("lat")
        .and_then(Value::as_f64)
        .ok_or_else(|| Error::OutputInvalid("jq output missing numeric \"lat\"".to_string()))?;
    let longitude = obj
        .get("lng")
        .and_then(Value::as_f64)
        .ok_or_else(|| Error::OutputInvalid("jq output missing numeric \"lng\"".to_string()))?;
    let accuracy = match obj.get("accuracy") {
        None | Some(Value::Null) => None,
        Some(Value::Number(n)) => Some(
            n.as_f64()
                .ok_or_else(|| Error::OutputInvalid("accuracy is not a number".to_string()))?,
        ),
        Some(_) => return Err(Error::OutputInvalid("accuracy must be numeric".to_string())),
    };
    let timestamp = match obj.get("timestamp") {
        None | Some(Value::Null) => None,
        Some(Value::Number(n)) => Some(
            n.as_u64()
                .ok_or_else(|| Error::OutputInvalid("timestamp must be an integer".to_string()))?,
        ),
        Some(_) => {
            return Err(Error::OutputInvalid(
                "timestamp must be an integer".to_string(),
            ));
        }
    };
    let description = match obj.get("description") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => {
            return Err(Error::OutputInvalid(
                "description must be a string".to_string(),
            ));
        }
    };
    ParsedLocation::build(
        latitude,
        longitude,
        accuracy,
        timestamp,
        description,
        default_accuracy,
    )
}

fn jq_command(empty_dir: &Path, filter: &FilterSource, null_input: bool) -> Command {
    let mut cmd = Command::new("jq");
    cmd.arg("-c").arg("-L").arg(empty_dir);
    if null_input {
        cmd.arg("-n");
    }
    match filter {
        FilterSource::Inline(text) => {
            cmd.arg("--").arg(text);
        }
        FilterSource::File(path) => {
            cmd.arg("-f").arg(path);
        }
    }
    cmd.process_group(0);
    // Bounded resource usage for the worker.
    unsafe {
        cmd.as_std_mut().pre_exec(|| {
            let cpu = libc::rlimit {
                rlim_cur: 30,
                rlim_max: 30,
            };
            libc::setrlimit(libc::RLIMIT_CPU, &cpu);
            let mem: u64 = 256 * 1024 * 1024;
            let as_limit = libc::rlimit {
                rlim_cur: mem,
                rlim_max: mem,
            };
            libc::setrlimit(libc::RLIMIT_AS, &as_limit);
            let nofile = libc::rlimit {
                rlim_cur: 64,
                rlim_max: 64,
            };
            libc::setrlimit(libc::RLIMIT_NOFILE, &nofile);
            Ok(())
        });
    }
    cmd
}

fn kill_process_group(pid: Option<u32>) {
    if let Some(pid) = pid {
        unsafe {
            libc::kill(-(pid as i32), libc::SIGKILL);
        }
    }
}

async fn read_limited<R: AsyncRead + Unpin>(
    reader: R,
    limit: usize,
) -> std::io::Result<(Vec<u8>, bool)> {
    let mut buf = Vec::new();
    let mut limited = reader.take(limit as u64 + 1);
    limited.read_to_end(&mut buf).await?;
    let exceeded = buf.len() > limit;
    if exceeded {
        buf.truncate(limit);
    }
    Ok((buf, exceeded))
}

fn truncate_stderr(stderr: &str) -> String {
    let trimmed = stderr.trim();
    if trimmed.len() > 300 {
        format!("{}…", truncate_utf8(trimmed, 300))
    } else {
        trimmed.to_string()
    }
}

struct EmptyJqDir {
    path: PathBuf,
}

impl EmptyJqDir {
    fn new() -> Result<Self> {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        use std::os::unix::fs::PermissionsExt;

        let template = std::env::temp_dir().join("ipclue-jq-XXXXXX");
        let bytes = template.as_os_str().as_bytes();
        let mut buf = Vec::with_capacity(bytes.len() + 1);
        buf.extend_from_slice(bytes);
        buf.push(0);
        let created = unsafe { libc::mkdtemp(buf.as_mut_ptr() as *mut libc::c_char) };
        if created.is_null() {
            return Err(Error::Config(format!(
                "create temporary jq directory: {}",
                std::io::Error::last_os_error()
            )));
        }
        let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        let path = PathBuf::from(std::ffi::OsString::from_vec(buf[..len].to_vec()));
        if let Err(e) = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o500)) {
            let _ = std::fs::remove_dir_all(&path);
            return Err(Error::Config(format!("chmod {}: {e}", path.display())));
        }
        Ok(Self { path })
    }
}

impl Drop for EmptyJqDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::FilterSource;
    use serde_json::json;

    fn inline(s: &str) -> FilterSource {
        FilterSource::Inline(s.to_string())
    }

    #[tokio::test]
    async fn version_and_filter_validation() {
        check_jq_version().await.unwrap();
        validate_filter(&inline("{lat: .lat, lng: .lng}"))
            .await
            .unwrap();
        let err = validate_filter(&inline("{")).await.unwrap_err();
        assert_eq!(err.kind(), "CONFIG_INVALID");
        validate_filter(&inline("error(\"boom\")")).await.unwrap();
    }

    #[test]
    fn empty_jq_dir_is_unique_and_cleaned_up() {
        let first = EmptyJqDir::new().unwrap();
        let second = EmptyJqDir::new().unwrap();
        assert_ne!(first.path, second.path);
        let first_path = first.path.clone();
        drop(first);
        assert!(!first_path.exists());
    }

    #[test]
    fn truncates_long_multibyte_stderr() {
        let input = format!("a{}", "é".repeat(200));
        let out = truncate_stderr(&input);
        let body = out
            .strip_suffix('…')
            .unwrap_or_else(|| panic!("missing ellipsis in {out:?}"));
        assert!(body.len() <= 300);
        assert!(body.chars().all(|c| c == 'a' || c == 'é'));
    }

    #[tokio::test]
    async fn parses_ipinfo_and_string_coordinates() {
        let value = json!({"loc": "12.3456,78.9012"});
        let got = parse(
            JqEngine::Jq,
            &inline("{lat: (.loc|split(\",\")[0]|tonumber), lng: (.loc|split(\",\")[1]|tonumber), accuracy: 5000}"),
            &value,
            Duration::from_secs(2),
            ParsedLocation::DEFAULT_ACCURACY,
        )
        .await
        .unwrap();
        assert_eq!(got.latitude, 12.3456);
        assert_eq!(got.longitude, 78.9012);
        assert_eq!(got.accuracy, 5000.0);

        let value = json!({"detail": {"latitude": "12.3456", "longitude": "78.9012"}});
        let got = parse(
            JqEngine::Jq,
            &inline("{lat: (.detail.latitude|tonumber), lng: (.detail.longitude|tonumber)}"),
            &value,
            Duration::from_secs(2),
            ParsedLocation::DEFAULT_ACCURACY,
        )
        .await
        .unwrap();
        assert_eq!(got.latitude, 12.3456);
    }

    #[tokio::test]
    async fn rejects_non_object_multiple_outputs_and_timeout() {
        let value = json!({"lat": 1.0, "lng": 2.0});
        let err = parse(
            JqEngine::Jq,
            &inline("1, 2"),
            &value,
            Duration::from_secs(2),
            ParsedLocation::DEFAULT_ACCURACY,
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind(), "PARSE_ERROR");

        let err = parse(
            JqEngine::Jq,
            &inline(".lat"),
            &value,
            Duration::from_secs(2),
            ParsedLocation::DEFAULT_ACCURACY,
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind(), "OUTPUT_INVALID");

        let err = parse(
            JqEngine::Jq,
            &inline("reduce range(0; 1000000000000) as $i (0; .+$i)"),
            &value,
            Duration::from_millis(200),
            ParsedLocation::DEFAULT_ACCURACY,
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind(), "PROVIDER_TIMEOUT");
    }

    #[tokio::test]
    async fn rejects_oversized_output() {
        let value = json!({"lat": 1.0, "lng": 2.0});
        let err = parse(
            JqEngine::Jq,
            &inline("{lat: 1, lng: 2, description: (\"x\" * 20000)}"),
            &value,
            Duration::from_secs(2),
            ParsedLocation::DEFAULT_ACCURACY,
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind(), "OUTPUT_INVALID");
    }
}
