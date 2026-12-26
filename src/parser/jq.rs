use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::time::timeout;

use crate::config::FilterSource;
use crate::error::{Error, Result, truncate_utf8};
use crate::types::ParsedLocation;

const MAX_JQ_OUTPUT_BYTES: usize = 16 * 1024;
const MAX_JQ_STDERR_BYTES: usize = 64 * 1024;
const FILTER_VALIDATE_TIMEOUT: Duration = Duration::from_secs(2);
const MIN_JQ_VERSION: (u32, u32, u32) = (1, 8, 2);

#[cfg(test)]
thread_local! {
    static JQ_PARSE_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn jq_parse_calls_on_thread() -> usize {
    JQ_PARSE_CALLS.with(|calls| calls.get())
}

pub async fn check_jq_version() -> Result<()> {
    let mut cmd = Command::new("jq");
    cmd.arg("--version")
        .env_clear()
        .env("PATH", "/usr/bin:/bin");
    check_jq_version_command(cmd).await
}

async fn check_jq_version_command(mut cmd: Command) -> Result<()> {
    cmd.process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd
        .spawn()
        .map_err(|e| Error::Config(format!("cannot run jq: {e}")))?;
    let pid = child.id();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let fut = async {
        let stdout_task = async {
            match stdout {
                Some(r) => read_limited(r, MAX_JQ_STDERR_BYTES).await,
                None => Ok((Vec::new(), false)),
            }
        };
        let stderr_task = async {
            match stderr {
                Some(r) => read_limited(r, MAX_JQ_STDERR_BYTES).await,
                None => Ok((Vec::new(), false)),
            }
        };
        tokio::join!(child.wait(), stdout_task, stderr_task)
    };
    let (status_res, stdout_res, stderr_res) = match timeout(Duration::from_secs(2), fut).await {
        Ok(results) => results,
        Err(_) => {
            terminate_and_reap(pid, &mut child).await?;
            return Err(Error::Config("jq --version timed out".to_string()));
        }
    };
    let status = match status_res {
        Ok(status) => status,
        Err(e) => {
            terminate_and_reap(pid, &mut child).await?;
            return Err(Error::Config(format!("waiting for jq: {e}")));
        }
    };
    let (stdout_bytes, stdout_exceeded) = match stdout_res {
        Ok(result) => result,
        Err(e) => return Err(Error::Config(format!("reading jq stdout: {e}"))),
    };
    let (stderr_bytes, _stderr_exceeded) = match stderr_res {
        Ok(result) => result,
        Err(e) => return Err(Error::Config(format!("reading jq stderr: {e}"))),
    };
    if stdout_exceeded {
        return Err(Error::Config("jq --version output too large".to_string()));
    }
    if !status.success() {
        let stderr_text = String::from_utf8_lossy(&stderr_bytes);
        return Err(Error::Config(format!(
            "jq --version failed: {}",
            truncate_stderr(&stderr_text)
        )));
    }
    let text = String::from_utf8_lossy(&stdout_bytes);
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

async fn terminate_and_reap(pid: Option<u32>, child: &mut tokio::process::Child) -> Result<()> {
    kill_process_group(pid);
    let _ = child.start_kill();
    match timeout(Duration::from_secs(1), child.wait()).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(e)) => Err(Error::Config(format!("waiting for jq: {e}"))),
        Err(_) => Err(Error::Config("jq --version reap timed out".to_string())),
    }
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
    filter: &FilterSource,
    input: &Value,
    timeout_ms_duration: Duration,
    default_accuracy: f64,
) -> Result<ParsedLocation> {
    parse_with_jq(filter, input, timeout_ms_duration, default_accuracy).await
}

async fn parse_with_jq(
    filter: &FilterSource,
    input: &Value,
    timeout_ms_duration: Duration,
    default_accuracy: f64,
) -> Result<ParsedLocation> {
    #[cfg(test)]
    JQ_PARSE_CALLS.with(|calls| calls.set(calls.get() + 1));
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
    let (_stderr_bytes, _stderr_exceeded) = stderr;
    if status.code() == Some(3) {
        return Err(Error::Config(format!(
            "jq exited with status {:?}: invalid jq filter",
            status.code()
        )));
    }
    if stdout_exceeded {
        return Err(Error::OutputInvalid(format!(
            "jq output exceeds {MAX_JQ_OUTPUT_BYTES} bytes"
        )));
    }
    if !status.success() {
        return Err(Error::Parse(format!(
            "jq exited with status {:?}: filter execution failed",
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
            &inline("1, 2"),
            &value,
            Duration::from_secs(2),
            ParsedLocation::DEFAULT_ACCURACY,
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind(), "PARSE_ERROR");

        let err = parse(
            &inline(".lat"),
            &value,
            Duration::from_secs(2),
            ParsedLocation::DEFAULT_ACCURACY,
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind(), "OUTPUT_INVALID");

        let err = parse(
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
            &inline("{lat: 1, lng: 2, description: (\"x\" * 20000)}"),
            &value,
            Duration::from_secs(2),
            ParsedLocation::DEFAULT_ACCURACY,
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind(), "OUTPUT_INVALID");
    }

    #[tokio::test]
    async fn parses_vore_gmaps_and_ipwho_sample_filters() {
        let vore = json!({"latitude": "12.3456", "longitude": "78.9012"});
        let got = parse(
            &inline("{lat: (.latitude|tonumber), lng: (.longitude|tonumber)}"),
            &vore,
            Duration::from_secs(2),
            ParsedLocation::DEFAULT_ACCURACY,
        )
        .await
        .unwrap();
        assert!((got.latitude - 12.3456).abs() < 1e-9);
        assert!((got.longitude - 78.9012).abs() < 1e-9);

        let gmaps = json!({"location": {"lat": 12.3456, "lng": 78.9012}, "accuracy": 1200});
        let got = parse(
            &inline("{lat: .location.lat, lng: .location.lng, accuracy: .accuracy}"),
            &gmaps,
            Duration::from_secs(2),
            ParsedLocation::DEFAULT_ACCURACY,
        )
        .await
        .unwrap();
        assert!((got.latitude - 12.3456).abs() < 1e-9);
        assert!((got.longitude - 78.9012).abs() < 1e-9);
        assert_eq!(got.accuracy, 1200.0);

        let ipwho = json!({
            "success": true,
            "latitude": 12.3456,
            "longitude": 78.9012,
            "city": "Example City"
        });
        let got = parse(
            &inline("{lat: .latitude, lng: .longitude, description: .city}"),
            &ipwho,
            Duration::from_secs(2),
            ParsedLocation::DEFAULT_ACCURACY,
        )
        .await
        .unwrap();
        assert!((got.latitude - 12.3456).abs() < 1e-9);
        assert!((got.longitude - 78.9012).abs() < 1e-9);
        assert_eq!(got.description, "Example City");
    }

    #[tokio::test]
    async fn rejects_missing_nonnumeric_and_out_of_range_fields() {
        for input in [
            json!({"lng": 2}),
            json!({"lat": "x", "lng": 2}),
            json!({"lat": 91, "lng": 2}),
            json!({"lat": 1, "lng": 2, "accuracy": -1}),
            json!({"lat": 1, "lng": 2, "timestamp": 1.5}),
        ] {
            let err = parse(
                &inline("."),
                &input,
                Duration::from_secs(2),
                ParsedLocation::DEFAULT_ACCURACY,
            )
            .await
            .unwrap_err();
            assert_eq!(err.kind(), "OUTPUT_INVALID", "input {input}: {err}");
        }

        let err = parse(
            &inline("empty"),
            &json!({}),
            Duration::from_secs(2),
            ParsedLocation::DEFAULT_ACCURACY,
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind(), "PARSE_ERROR");
    }

    #[tokio::test]
    async fn jq_child_env_and_module_paths_are_isolated() {
        struct EnvGuard;
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                unsafe { std::env::remove_var("IPCLUE_TEST_SECRET") };
            }
        }

        unsafe { std::env::set_var("IPCLUE_TEST_SECRET", "parent-secret") };
        let env_guard = EnvGuard;
        let got = parse(
            &inline(
                "if ($ENV.IPCLUE_TEST_SECRET // \"\") == \"\" then {lat: 1, lng: 2} else error(\"secret leaked\") end",
            ),
            &json!({}),
            Duration::from_secs(2),
            ParsedLocation::DEFAULT_ACCURACY,
        )
        .await
        .unwrap();
        assert_eq!(got.latitude, 1.0);
        assert_eq!(got.longitude, 2.0);
        drop(env_guard);

        struct DirGuard(std::path::PathBuf);
        impl Drop for DirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("ipclue-jq-mod-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dir_guard = DirGuard(dir.clone());
        std::fs::write(dir.join("evil.jq"), "{lat: 1, lng: 2}").unwrap();
        std::fs::write(dir.join("main.jq"), "include \"evil\"; .").unwrap();
        let result = parse(
            &FilterSource::File(dir.join("main.jq")),
            &json!({"lat": 1.0, "lng": 2.0}),
            Duration::from_secs(2),
            ParsedLocation::DEFAULT_ACCURACY,
        )
        .await;
        assert!(
            result.is_err(),
            "filter directory module was loaded: {result:?}"
        );
        drop(dir_guard);
    }

    #[tokio::test]
    async fn rejects_recursive_filter_within_timeout() {
        let started = std::time::Instant::now();
        let err = parse(
            &inline("def f: f; f"),
            &json!({}),
            Duration::from_millis(500),
            ParsedLocation::DEFAULT_ACCURACY,
        )
        .await
        .unwrap_err();
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(2),
            "recursive filter took {elapsed:?}: {err}"
        );
        assert!(
            matches!(err.kind(), "PARSE_ERROR" | "PROVIDER_TIMEOUT"),
            "unexpected error kind: {err}"
        );
    }

    #[tokio::test]
    async fn rejects_low_jq_version_with_fake_command() {
        let mut old = Command::new("/bin/sh");
        old.arg("-c").arg("echo jq-1.7.0");
        let err = check_jq_version_command(old).await.unwrap_err();
        assert_eq!(err.kind(), "CONFIG_INVALID");
        assert!(err.to_string().contains("too old"), "{err}");

        let mut current = Command::new("/bin/sh");
        current.arg("-c").arg("echo jq-1.8.2");
        check_jq_version_command(current).await.unwrap();

        let mut huge = Command::new("/bin/sh");
        huge.arg("-c").arg("printf '%070000d' 0");
        let err = check_jq_version_command(huge).await.unwrap_err();
        assert_eq!(err.kind(), "CONFIG_INVALID");
        assert!(
            err.to_string().contains("jq --version output too large"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn rejects_hanging_jq_version_and_reaps_process() {
        struct FileGuard(std::path::PathBuf);
        impl Drop for FileGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let pid_file = std::env::temp_dir().join(format!(
            "ipclue-jq-version-{}-{nanos}.pid",
            std::process::id()
        ));
        let _guard = FileGuard(pid_file.clone());
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c")
            .arg("echo $$ > \"$1\"; exec sleep 30")
            .arg("sh")
            .arg(&pid_file);
        let started = std::time::Instant::now();
        let err = tokio::time::timeout(Duration::from_secs(4), check_jq_version_command(cmd))
            .await
            .expect("version check ignored its internal timeout")
            .unwrap_err();
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(4),
            "version check took {elapsed:?}"
        );
        assert_eq!(err.kind(), "CONFIG_INVALID");
        assert!(err.to_string().contains("jq --version timed out"), "{err}");
        let pid_text = std::fs::read_to_string(&pid_file).unwrap();
        let pid: u32 = pid_text.trim().parse().unwrap();
        assert!(
            !std::path::Path::new(&format!("/proc/{pid}")).exists(),
            "process {pid} still exists after jq version timeout"
        );
    }
}
