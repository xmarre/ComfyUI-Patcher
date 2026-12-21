use regex::RegexBuilder;
use std::path::Path;
use std::process::{Output, Stdio};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use tokio::process::{Child, Command};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x08000000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WslPath {
    pub distro: String,
    pub linux_path: String,
}

pub fn parse_wsl_unc_path(path: &Path) -> Option<WslPath> {
    let raw = path.to_string_lossy().replace('/', "\\");
    let re = RegexBuilder::new(
        r"^(?:\\\\\?\\UNC\\|\\\\)(?:wsl\.localhost|wsl\$)\\(?P<distro>[^\\]+)(?P<rest>\\.*)?$",
    )
    .case_insensitive(true)
    .build()
    .unwrap();
    let caps = re.captures(&raw)?;
    let distro = caps.name("distro")?.as_str().to_string();
    let rest = caps.name("rest").map(|m| m.as_str()).unwrap_or("");
    let linux_path = if rest.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", rest.trim_start_matches('\\').replace('\\', "/"))
    };
    Some(WslPath { distro, linux_path })
}

fn is_wsl_launcher(program: &str) -> bool {
    Path::new(program)
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            name.eq_ignore_ascii_case("wsl.exe") || name.eq_ignore_ascii_case("wsl")
        })
}

/// Environment and time limit for a command that must not wait indefinitely.
#[derive(Debug, Clone, Copy)]
pub struct CommandBounds<'a> {
    pub env: &'a [(&'a str, &'a str)],
    pub limit: Duration,
}

const WSL_KILL_GRACE: Duration = Duration::from_secs(10);

fn build_command(program: &str, args: &[String], cwd: Option<&Path>) -> std::io::Result<Command> {
    build_command_with_bounds(program, args, cwd, None)
}

fn build_command_with_bounds(
    program: &str,
    args: &[String],
    cwd: Option<&Path>,
    bounds: Option<CommandBounds<'_>>,
) -> std::io::Result<Command> {
    let cwd_wsl = cwd.and_then(parse_wsl_unc_path);
    let program_wsl = parse_wsl_unc_path(Path::new(program));

    if is_wsl_launcher(program) {
        let mut command = Command::new(program);
        command.args(args);
        if cwd_wsl.is_none() {
            if let Some(cwd) = cwd {
                command.current_dir(cwd);
            }
        }
        return Ok(command);
    }

    if let Some(context) = cwd_wsl.as_ref().or(program_wsl.as_ref()) {
        if let (Some(cwd_wsl), Some(program_wsl)) = (cwd_wsl.as_ref(), program_wsl.as_ref()) {
            if cwd_wsl.distro != program_wsl.distro {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!(
                        "WSL cwd distro '{}' does not match program distro '{}'",
                        cwd_wsl.distro, program_wsl.distro
                    ),
                ));
            }
        }
        let mut command = Command::new("wsl.exe");
        command.arg("-d").arg(&context.distro);
        if let Some(cwd_wsl) = cwd_wsl.as_ref() {
            command.arg("--cd").arg(&cwd_wsl.linux_path);
        }
        let effective_program = match program_wsl.as_ref() {
            Some(wsl_program) if wsl_program.distro == context.distro => {
                wsl_program.linux_path.as_str()
            }
            _ => program,
        };
        command.arg("--exec");
        if let Some(bounds) = bounds {
            // Killing wsl.exe does not reliably stop the Linux process, and
            // Windows environment variables do not cross into WSL.
            command
                .args(["timeout", "-k"])
                .arg(WSL_KILL_GRACE.as_secs().to_string())
                .arg(bounds.limit.as_secs().to_string())
                .arg("env")
                .args(bounds.env.iter().map(|(key, value)| format!("{key}={value}")));
        }
        command.arg(effective_program);
        command.args(args);
        return Ok(command);
    }

    let mut command = Command::new(program);
    command.args(args);
    if let Some(bounds) = bounds {
        command.envs(bounds.env.iter().copied());
    }
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    Ok(command)
}

pub(crate) fn configure_managed_spawn_command(command: &mut Command) {
    command.kill_on_drop(true);
}

pub(crate) fn configure_hidden_output_command(command: &mut Command) {
    command.kill_on_drop(true);
    command.stdin(Stdio::null());
    #[cfg(windows)]
    {
        command.as_std_mut().creation_flags(CREATE_NO_WINDOW);
    }
}

pub async fn output_command(
    program: &str,
    args: &[String],
    cwd: Option<&Path>,
) -> std::io::Result<Output> {
    let mut command = build_command(program, args, cwd)?;
    configure_hidden_output_command(&mut command);
    command.output().await
}

pub async fn output_command_bounded(
    program: &str,
    args: &[String],
    cwd: Option<&Path>,
    bounds: CommandBounds<'_>,
) -> std::io::Result<Output> {
    let mut command = build_command_with_bounds(program, args, cwd, Some(bounds))?;
    configure_hidden_output_command(&mut command);
    let runs_in_wsl = cwd.and_then(parse_wsl_unc_path).is_some()
        || parse_wsl_unc_path(Path::new(program)).is_some();
    // Inside WSL, let the Linux-side limit expire first so it can clean up.
    let deadline = if runs_in_wsl {
        bounds.limit + WSL_KILL_GRACE * 2
    } else {
        bounds.limit
    };
    let started = Instant::now();
    let timed_out = || {
        std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("timed out after {} seconds", bounds.limit.as_secs()),
        )
    };
    let output = tokio::time::timeout(deadline, command.output())
        .await
        .map_err(|_| timed_out())??;
    if runs_in_wsl && !output.status.success() && started.elapsed() >= bounds.limit {
        return Err(timed_out());
    }
    Ok(output)
}

pub async fn stream_command(
    program: &str,
    args: &[String],
    cwd: &Path,
    input: &[u8],
    mut on_line: impl FnMut(&str),
) -> std::io::Result<Output> {
    let mut command = build_command(program, args, Some(cwd))?;
    configure_hidden_output_command(&mut command);
    command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn()?;
    let mut stdin = child.stdin.take().expect("piped stdin");
    stdin.write_all(input).await?;
    drop(stdin);
    let mut stdout = BufReader::new(child.stdout.take().expect("piped stdout"));
    let mut stderr = BufReader::new(child.stderr.take().expect("piped stderr"));
    let mut stdout_tail = Vec::new();
    let mut stderr_tail = Vec::new();
    let mut stdout_line = Vec::new();
    let mut stderr_line = Vec::new();
    let mut stdout_open = true;
    let mut stderr_open = true;

    while stdout_open || stderr_open {
        tokio::select! {
            n = stdout.read_until(b'\n', &mut stdout_line), if stdout_open => {
                stdout_open = n? != 0;
                handle_output_line(&mut stdout_line, &mut stdout_tail, &mut on_line);
            }
            n = stderr.read_until(b'\n', &mut stderr_line), if stderr_open => {
                stderr_open = n? != 0;
                handle_output_line(&mut stderr_line, &mut stderr_tail, &mut on_line);
            }
        }
    }

    Ok(Output {
        status: child.wait().await?,
        stdout: stdout_tail,
        stderr: stderr_tail,
    })
}

fn handle_output_line(line: &mut Vec<u8>, tail: &mut Vec<u8>, on_line: &mut impl FnMut(&str)) {
    const TAIL_LIMIT: usize = 64 * 1024;
    if line.is_empty() {
        return;
    }
    for update in String::from_utf8_lossy(line).split('\r') {
        on_line(update.trim());
    }
    let retained = &line[line.len().saturating_sub(TAIL_LIMIT)..];
    let discard = (tail.len() + retained.len()).saturating_sub(TAIL_LIMIT);
    tail.drain(..discard);
    tail.extend_from_slice(retained);
    line.clear();
}

pub fn spawn_command(program: &str, args: &[String], cwd: Option<&Path>) -> std::io::Result<Child> {
    let mut command = build_command(program, args, cwd)?;
    configure_managed_spawn_command(&mut command);
    command.spawn()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn parses_extended_wsl_unc_paths() {
        let parsed = parse_wsl_unc_path(Path::new(
            r"\\?\UNC\wsl.localhost\Ubuntu-22.04\home\toor\ComfyUI\custom_nodes",
        ))
        .unwrap();
        assert_eq!(parsed.distro, "Ubuntu-22.04");
        assert_eq!(parsed.linux_path, "/home/toor/ComfyUI/custom_nodes");
    }

    #[test]
    fn parses_plain_wsl_unc_paths() {
        let parsed = parse_wsl_unc_path(Path::new(
            r"\\wsl.localhost\Ubuntu-22.04\home\toor\ComfyUI",
        ))
        .unwrap();
        assert_eq!(parsed.distro, "Ubuntu-22.04");
        assert_eq!(parsed.linux_path, "/home/toor/ComfyUI");
    }

    #[test]
    fn parses_uppercase_wsl_hostnames() {
        let parsed = parse_wsl_unc_path(Path::new(
            r"\\WSL.LOCALHOST\Ubuntu-22.04\home\toor\ComfyUI",
        ))
        .unwrap();
        assert_eq!(parsed.distro, "Ubuntu-22.04");
        assert_eq!(parsed.linux_path, "/home/toor/ComfyUI");
    }

    #[test]
    fn ignores_non_wsl_paths() {
        assert!(parse_wsl_unc_path(&PathBuf::from(r"C:\ComfyUI")).is_none());
        assert!(parse_wsl_unc_path(Path::new("/home/toor/ComfyUI")).is_none());
    }

    #[test]
    fn build_command_translates_wsl_unc_programs() {
        let cwd = Path::new(r"\\wsl.localhost\Ubuntu-22.04\home\toor\ComfyUI");
        let program = r"\\wsl.localhost\Ubuntu-22.04\home\toor\miniconda3\envs\comfy\bin\python";
        let command = build_command(program, &["-m".to_string(), "pip".to_string()], Some(cwd))
            .unwrap();
        let program_dbg = format!("{:?}", command.as_std().get_program());
        let args_dbg = format!("{:?}", command.as_std().get_args().collect::<Vec<_>>());
        assert!(program_dbg.contains("wsl.exe"));
        assert!(args_dbg.contains("/home/toor/miniconda3/envs/comfy/bin/python"));
        assert!(!args_dbg.contains(r"\\wsl.localhost\Ubuntu-22.04\home\toor\miniconda3\envs\comfy\bin\python"));
    }

    #[test]
    fn build_command_uses_wsl_exec_for_shell_sensitive_arguments() {
        let cwd = Path::new(r"\\wsl.localhost\Ubuntu-22.04\home\toor\ComfyUI");
        let args = vec![
            "for-each-ref".to_string(),
            "--format=%(refname:short)".to_string(),
            "--points-at".to_string(),
            "4f4856de52d9b6067d51eaa4962515bdd7f3f1a7".to_string(),
            "refs/remotes/origin".to_string(),
        ];
        let command = build_command("git", &args, Some(cwd)).unwrap();
        let actual = command
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();

        assert_eq!(
            actual,
            vec![
                "-d",
                "Ubuntu-22.04",
                "--cd",
                "/home/toor/ComfyUI",
                "--exec",
                "git",
                "for-each-ref",
                "--format=%(refname:short)",
                "--points-at",
                "4f4856de52d9b6067d51eaa4962515bdd7f3f1a7",
                "refs/remotes/origin",
            ]
        );
    }

    #[test]
    fn bounded_wsl_command_applies_limit_and_environment_inside_linux() {
        let command = build_command_with_bounds(
            "git",
            &["fetch".to_string(), "origin".to_string()],
            Some(Path::new(r"\\wsl.localhost\Ubuntu-22.04\home\toor\ComfyUI")),
            Some(CommandBounds {
                env: &[("GIT_TERMINAL_PROMPT", "0")],
                limit: Duration::from_secs(900),
            }),
        )
        .unwrap();
        let actual = command
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(
            actual[4..],
            [
                "--exec",
                "timeout",
                "-k",
                "10",
                "900",
                "env",
                "GIT_TERMINAL_PROMPT=0",
                "git",
                "fetch",
                "origin",
            ]
        );
    }

    #[test]
    fn build_command_rejects_mixed_wsl_distros() {
        let cwd = Path::new(r"\\wsl.localhost\Ubuntu-22.04\home\toor\ComfyUI");
        let program = r"\\wsl.localhost\Debian\home\toor\bin\python";
        let err = build_command(program, &[], Some(cwd)).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn build_command_does_not_rewrap_explicit_wsl_launcher_with_wsl_unc_cwd() {
        let cwd = Path::new(r"\\wsl.localhost\Ubuntu-22.04\home\toor\ComfyUI");
        let args = vec![
            "-d".to_string(),
            "Ubuntu-22.04".to_string(),
            "--".to_string(),
            "/home/toor/start_comfyui.sh".to_string(),
            "--front-end-root".to_string(),
            "/mnt/c/Users/marre/source/repos/ComfyUI_frontend/dist".to_string(),
        ];
        let command = build_command("wsl.exe", &args, Some(cwd)).unwrap();

        let program_dbg = format!("{:?}", command.as_std().get_program());
        let args_dbg = format!("{:?}", command.as_std().get_args().collect::<Vec<_>>());

        assert!(program_dbg.contains("wsl.exe"));
        assert!(args_dbg.contains("start_comfyui.sh"));
        assert!(!args_dbg.contains("--cd"));
    }
}
