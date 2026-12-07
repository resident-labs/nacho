use nacho_contracts::services;
use nacho_contracts::ui::{UiActionReq, UiActionRes};
use serde_json::Value;

use crate::branch;
use crate::client;
use crate::commit;
use crate::host::{Host, HostError, decode, encode};
use crate::ops;
use crate::tools;

pub(crate) async fn mount<H: Host>(host: &H) -> Result<(), HostError> {
    tools::register_tools(host).await;
    let _ = client::sync_account(host).await;
    Ok(())
}

pub(crate) async fn unmount<H: Host>(host: &H) -> Result<(), HostError> {
    tools::unregister_tools(host).await;
    Ok(())
}

pub(crate) async fn dispatch<H: Host>(
    host: &H,
    service: &str,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    if service != services::GITHUB {
        return Err(unknown(service, method));
    }
    match method {
        "status" => encode(&client::sync_account(host).await?),
        "configure" => encode(&client::configure(host, decode(input)?).await?),
        "sign_in" => encode(&client::sign_in_gh_cli(host).await?),
        "sign_out" => encode(&client::sign_out(host).await?),
        "get_credential" => encode(&client::get_credential(host, decode(input)?).await?),
        "whoami" => encode(&ops::whoami(host).await?),
        "invoke_tool" => encode(&tools::invoke_tool(host, decode(input)?).await?),
        "ui_action" => encode(&ui_action(host, decode(input)?).await?),
        _ => dispatch_op(host, service, method, input).await,
    }
}

async fn dispatch_op<H: Host>(
    host: &H,
    service: &str,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    match method {
        "create_repo" => ops::create_repo(host, decode(input)?).await,
        "create_branch" => ops::create_branch(host, decode(input)?).await,
        "read_branch" => branch::read_branch(host, decode(input)?).await,
        "get_file" => ops::get_file(host, decode(input)?).await,
        "put_file" => ops::put_file(host, decode(input)?).await,
        "commit_files" => {
            let args = decode(input).map_err(commit::pre_publish_error)?;
            commit::commit_files(host, args).await
        }
        _ => dispatch_pr_and_issue_op(host, service, method, input).await,
    }
}

async fn dispatch_pr_and_issue_op<H: Host>(
    host: &H,
    service: &str,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    match method {
        "create_pr" => ops::create_pr(host, decode(input)?).await,
        "list_prs" => ops::list_prs(host, decode(input)?).await,
        "read_pr" => ops::read_pr(host, decode(input)?).await,
        "merge_pr" => ops::merge_pr(host, decode(input)?).await,
        "create_issue" => ops::create_issue(host, decode(input)?).await,
        "list_issues" => ops::list_issues(host, decode(input)?).await,
        "read_issue" => ops::read_issue(host, decode(input)?).await,
        "comment_issue" => ops::comment_issue(host, decode(input)?).await,
        _ => Err(unknown(service, method)),
    }
}

async fn ui_action<H: Host>(host: &H, request: UiActionReq) -> Result<UiActionRes, HostError> {
    let outcome = match request.action_id.as_str() {
        "sign_in" => client::sign_in_gh_cli(host).await,
        "sign_out" => client::sign_out(host).await,
        "configure" => client::configure(host, decode(request.payload)?).await,
        other => {
            return Ok(UiActionRes {
                ok: false,
                message: Some(format!("unsupported github action {other}")),
                data: Value::Null,
            });
        }
    };
    match outcome {
        Ok(status) => Ok(UiActionRes {
            ok: true,
            message: None,
            data: encode(&status)?,
        }),
        Err(error) => Ok(UiActionRes {
            ok: false,
            message: Some(error.message),
            data: Value::Null,
        }),
    }
}

fn unknown(service: &str, method: &str) -> HostError {
    HostError::new(
        "unknown_method",
        format!("unsupported call {service}.{method}"),
    )
}
