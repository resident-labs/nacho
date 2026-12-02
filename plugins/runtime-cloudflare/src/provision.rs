use nacho_contracts::projects::{ShellRunReq, ShellRunRes};
use nacho_contracts::services;

use crate::host::{Host, HostError, call_json};

const WORKER_DIR: &str = "plugins/runtime-cloudflare/worker";
const R2_BUCKET: &str = "nacho-storage";
const SHELL_TIMEOUT_MS: u64 = 180_000;

pub(crate) struct ProvisionedWorker {
    pub account: String,
    pub worker_url: String,
    pub api_token: String,
}

pub(crate) async fn login<H: Host>(host: &H) -> Result<String, HostError> {
    if let Some(account) = whoami(host).await? {
        return Ok(account);
    }
    let res = run_wrangler(host, ".", "login", None).await?;
    if res.exit_code != 0 {
        return Err(HostError::new(
            "cloudflare_auth",
            non_empty_error(&combined(&res), "Cloudflare sign-in was cancelled."),
        ));
    }
    whoami(host)
        .await?
        .ok_or_else(|| HostError::new("cloudflare_auth", "Cloudflare sign-in was not completed."))
}

pub(crate) async fn provision<H: Host>(
    host: &H,
    fallback_account: String,
) -> Result<ProvisionedWorker, HostError> {
    let dir = resolve_worker_dir(host).await?;
    ensure_r2_storage(host, &dir).await;
    let mut deploy = run_wrangler(host, &dir, "deploy", None).await?;
    if deploy.exit_code != 0 && should_fallback_isolate(&combined(&deploy)) {
        deploy = run_wrangler(host, &dir, "deploy -c wrangler.isolate.toml", None).await?;
    }
    if deploy.exit_code != 0 {
        return Err(HostError::new(
            "cloudflare_provision",
            non_empty_error(&combined(&deploy), "Automatic Cloudflare setup failed."),
        ));
    }
    let output = combined(&deploy);
    let worker_url = extract_workers_url(&output).ok_or_else(|| {
        HostError::new(
            "cloudflare_provision",
            "Worker deployed, but no workers.dev URL was returned.",
        )
    })?;
    let api_token = generate_token(host).await?;
    let secret = run_wrangler(
        host,
        &dir,
        "secret put NACHO_API_TOKEN",
        Some(api_token.clone()),
    )
    .await?;
    if secret.exit_code != 0 {
        return Err(HostError::new(
            "cloudflare_provision",
            non_empty_error(
                &combined(&secret),
                "Worker deployed, but setting NACHO_API_TOKEN failed.",
            ),
        ));
    }
    let account = whoami(host)
        .await
        .ok()
        .flatten()
        .unwrap_or(fallback_account);
    Ok(ProvisionedWorker {
        account,
        worker_url,
        api_token,
    })
}

pub(crate) async fn whoami<H: Host>(host: &H) -> Result<Option<String>, HostError> {
    let res = run_wrangler(host, ".", "whoami", None).await?;
    let text = combined(&res);
    let signed_in = res.exit_code == 0 && !text.to_ascii_lowercase().contains("not authenticated");
    if signed_in {
        Ok(Some(
            extract_account_name(&text).unwrap_or_else(|| "Cloudflare".to_owned()),
        ))
    } else {
        Ok(None)
    }
}

async fn resolve_worker_dir<H: Host>(host: &H) -> Result<String, HostError> {
    let cmd = format!(
        "if [ -f {WORKER_DIR}/wrangler.toml ]; then printf '%s' {WORKER_DIR}; \
         elif [ -f worker/wrangler.toml ]; then printf '%s' worker; else exit 1; fi"
    );
    let res = run_shell(host, ".", &cmd, None).await?;
    let path = res.stdout.trim();
    if res.exit_code == 0 && !path.is_empty() {
        Ok(path.to_owned())
    } else {
        Err(HostError::new(
            "cloudflare_provision",
            format!("Could not find `{WORKER_DIR}/wrangler.toml` to deploy your Cloudflare worker."),
        ))
    }
}

async fn generate_token<H: Host>(host: &H) -> Result<String, HostError> {
    let res = run_shell(host, ".", "od -An -tx1 -N32 /dev/urandom | tr -d ' \\n'", None).await?;
    let token = res.stdout.trim().to_owned();
    if res.exit_code == 0 && token.len() >= 32 {
        Ok(token)
    } else {
        Err(HostError::new(
            "cloudflare_provision",
            "Failed to generate NACHO_API_TOKEN.",
        ))
    }
}

async fn run_wrangler<H: Host>(
    host: &H,
    cwd: &str,
    subcommand: &str,
    stdin: Option<String>,
) -> Result<ShellRunRes, HostError> {
    let cmd = format!(
        "if command -v wrangler >/dev/null 2>&1; then wrangler {subcommand}; \
         else npx --yes wrangler {subcommand}; fi"
    );
    run_shell(host, cwd, &cmd, stdin).await
}

async fn run_shell<H: Host>(
    host: &H,
    cwd: &str,
    command: &str,
    stdin: Option<String>,
) -> Result<ShellRunRes, HostError> {
    let req = ShellRunReq {
        cwd: cwd.to_owned(),
        command: command.to_owned(),
        timeout_ms: Some(SHELL_TIMEOUT_MS),
        session_id: None,
        stdin,
    };
    call_json(host, services::SHELL_LOCAL, "run", &req).await
}

async fn ensure_r2_storage<H: Host>(host: &H, cwd: &str) {
    let cmd = format!(
        "W=$(command -v wrangler || echo 'npx --yes wrangler'); \
         $W r2 bucket create {R2_BUCKET} >/dev/null 2>&1 || true; \
         $W r2 bucket lifecycle add {R2_BUCKET} nacho-sessions-ttl sessions/ --expire-days 7 --abort-multipart-days 1 -y >/dev/null 2>&1 || true; \
         $W r2 bucket lifecycle add {R2_BUCKET} nacho-cache-ttl cache/ --expire-days 14 --abort-multipart-days 1 -y >/dev/null 2>&1 || true"
    );
    let _ = run_shell(host, cwd, &cmd, None).await;
}

fn should_fallback_isolate(output: &str) -> bool {
    let lower = output.to_ascii_lowercase();
    lower.contains("container")
        || lower.contains("paid plan")
        || lower.contains("workers paid")
        || lower.contains("docker")
        || lower.contains("registry")
        || lower.contains("r2")
}

fn combined(res: &ShellRunRes) -> String {
    format!("{}\n{}", res.stdout, res.stderr)
}

fn non_empty_error(raw: &str, fallback: &str) -> String {
    if let Some(line) = raw
        .lines()
        .map(str::trim)
        .find(|line| line.contains("[ERROR]") || line.contains("Error:"))
    {
        return line
            .trim_start_matches('✘')
            .trim()
            .trim_start_matches("[ERROR]")
            .trim()
            .to_owned();
    }
    raw.lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.contains("Logs were written to"))
        .map_or_else(|| fallback.to_owned(), str::to_owned)
}

pub(crate) fn extract_workers_url(output: &str) -> Option<String> {
    for token in output.split_whitespace() {
        let cleaned = token.trim_matches(|ch: char| ",.;()[]\"'".contains(ch));
        if (cleaned.starts_with("https://") || cleaned.starts_with("http://"))
            && cleaned.contains("workers.dev")
        {
            return Some(cleaned.trim_end_matches('/').to_owned());
        }
    }
    None
}

pub(crate) fn extract_account_name(output: &str) -> Option<String> {
    for line in output.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix('│') {
            let cells: Vec<&str> = rest
                .split('│')
                .map(str::trim)
                .filter(|cell| !cell.is_empty())
                .collect();
            if cells.len() >= 2 && cells[0] != "Account Name" && !cells[0].starts_with('─') {
                return Some(cells[0].to_owned());
            }
        }
        if let Some(rest) = trimmed.split("associated with the email ").nth(1) {
            let email = rest.trim().trim_end_matches('.');
            if !email.is_empty() {
                return Some(email.to_owned());
            }
        }
    }
    None
}
