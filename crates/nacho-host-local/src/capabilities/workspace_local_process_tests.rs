use std::error::Error;
use std::io;
use std::os::unix::process::ExitStatusExt;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdout, Command};
use tokio::time::timeout;

use super::terminate_process_group;

const WAIT: Duration = Duration::from_secs(5);

fn spawn_group(script: &str) -> io::Result<Child> {
    Command::new("sh")
        .args(["-c", script])
        .process_group(0)
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
}

async fn read_line(output: &mut BufReader<ChildStdout>) -> Result<String, Box<dyn Error>> {
    let mut line = String::new();
    timeout(WAIT, output.read_line(&mut line)).await??;
    Ok(line)
}

async fn assert_group_termination(
    trap: &str,
    expected_signal: libc::c_int,
) -> Result<(), Box<dyn Error>> {
    let mut target = spawn_group(&format!(
        "{trap}; exec 3<&0; (printf 'descendant ready\\n'; IFS= read -r line <&3) & wait"
    ))?;
    let _target_input = target.stdin.take().ok_or("missing target stdin pipe")?;
    let mut target_output =
        BufReader::new(target.stdout.take().ok_or("missing target stdout pipe")?);
    assert_eq!(read_line(&mut target_output).await?, "descendant ready\n");

    let mut bystander = spawn_group("IFS= read -r line && printf '%s\\n' \"$line\"")?;
    let mut bystander_input = bystander
        .stdin
        .take()
        .ok_or("missing bystander stdin pipe")?;
    let mut bystander_output = BufReader::new(
        bystander
            .stdout
            .take()
            .ok_or("missing bystander stdout pipe")?,
    );

    let pid = target.id();
    timeout(WAIT, terminate_process_group(pid, &mut target)).await?;
    assert_eq!(target.wait().await?.signal(), Some(expected_signal));
    assert_eq!(
        read_line(&mut target_output).await?,
        "",
        "descendant still holds stdout open"
    );

    bystander_input.write_all(b"still running\n").await?;
    assert_eq!(read_line(&mut bystander_output).await?, "still running\n");
    assert!(timeout(WAIT, bystander.wait()).await??.success());
    Ok(())
}

#[tokio::test]
async fn termination_signals_only_the_target_process_group() -> Result<(), Box<dyn Error>> {
    assert_group_termination("trap - TERM", libc::SIGTERM).await
}

#[tokio::test]
async fn termination_escalates_when_the_process_group_ignores_term() -> Result<(), Box<dyn Error>> {
    assert_group_termination("trap '' TERM", libc::SIGKILL).await
}
