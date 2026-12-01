pub const CONTRACTS_VERSION: &str = env!("CARGO_PKG_VERSION");

pub mod services {
    pub const STORAGE: &str = "service.storage";
    pub const HTTP: &str = "service.http";
    pub const SESSION: &str = "service.session";
    pub const LLM: &str = "service.llm";
    pub const WORKSPACE: &str = "service.workspace";
    pub const EXEC: &str = "service.exec";
    pub const CODEMODE: &str = "service.codemode";
    pub const LOOP: &str = "service.loop";
    pub const RPC: &str = "service.rpc";
    pub const UI: &str = "service.ui";
    pub const KERNEL_CONTROL: &str = "service.kernel_control";
    pub const RUNTIMES: &str = "service.runtimes";
    pub const ACCOUNTS: &str = "service.accounts";
    pub const ENV: &str = "service.env";
    pub const PROVIDERS: &str = "service.providers";
    pub const MODEL_CATALOG: &str = "service.model_catalog";
    pub const PROJECTS: &str = "service.projects";
    pub const TOOLS: &str = "service.tools";
    pub const COMMANDS: &str = "service.commands";
    pub const ORCHESTRATION: &str = "service.orchestration";
    pub const SWARM: &str = "service.swarm";
    pub const GITHUB: &str = "service.github";
    pub const FS_LOCAL: &str = "service.fs_local";
    pub const SHELL_LOCAL: &str = "service.shell_local";
    pub const GIT_LOCAL: &str = "service.git_local";
    pub const PLUGIN_REPOS: &str = "service.plugin_repos";
    pub const BROWSER_AUTH: &str = "service.browser_auth";
    pub const DEVTOOLS: &str = "service.devtools";
    pub const TIMER: &str = "service.timer";
    pub const FILE_STORE: &str = "service.file_store";
    pub const MEDIA_VIEWER: &str = "service.media_viewer";
}

pub mod topics {
    pub const SESSION_EVENT: &str = "session.event";
    pub const AGENT_STEP: &str = "agent.step";
    pub const AGENT_SYSTEM_PROMPT: &str = "agent.system_prompt";
    pub const AGENT_POST_COMPACT: &str = "agent.post_compact";
    pub const AGENT_PRE_MODEL: &str = "agent.pre_model";
    pub const AGENT_THINKING: &str = "agent.thinking";
    pub const AGENT_DELTA: &str = "agent.delta";
    pub const AGENT_TOOL_CALL: &str = "agent.tool_call";
    pub const AGENT_TOOL_RESULT: &str = "agent.tool_result";
    pub const EXEC_OUTPUT: &str = "exec.output";
    pub const AGENT_DONE: &str = "agent.done";
    pub const AGENT_CANCELLED: &str = "agent.cancelled";
    pub const UI_UPDATED: &str = "ui.updated";
    pub const ORCHESTRATION_UPDATED: &str = "orchestration.updated";
    pub const SWARM_UPDATED: &str = "swarm.updated";
    pub const GITHUB_UPDATED: &str = "github.updated";
    pub const PLUGIN_DEACTIVATED: &str = "kernel.plugin.deactivated";
}

pub mod timer;
pub mod storage;
pub mod http;
pub mod session;
pub mod llm;
pub mod workspace;
pub mod exec;
pub mod agent;
pub mod protocol;
pub mod ui;
pub mod accounts;
pub mod browser_auth;
pub mod runtime;
pub mod providers;
pub mod model_catalog;
pub mod projects;
pub mod tools;
pub mod commands;
pub mod orchestration;
pub mod swarm;
pub mod github;
pub mod file_store;
pub mod media_viewer;
