use nacho_contracts::compute::ComputeCapability;
use nacho_kernel::{KernelError, Payload};
use serde_json::{Value, json};

const CONTAINER_JS_PRELUDE: &str = r#"const nfs=require("node:fs"),np=require("node:path");const root=process.cwd();const skip=new Set([".git","target","node_modules"]);const norm=(p)=>String(p||"").replace(/\\/g,"/").replace(/^\.\/+/,"").replace(/^\/+/,"");const safe=(p)=>{const rel=norm(p);const full=np.resolve(root,rel);if(full!==root&&!full.startsWith(root+np.sep))throw new Error("path outside workspace: "+p);return[rel,full];};const walk=(dir,base,out)=>{let entries=[];try{entries=nfs.readdirSync(dir,{withFileTypes:true});}catch{return;}for(const e of entries){if(skip.has(e.name))continue;const rel=base?base+"/"+e.name:e.name;const full=np.join(dir,e.name);if(e.isDirectory())walk(full,rel,out);else if(e.isFile())out.push(rel);}};const listFiles=(prefix="")=>{const p=norm(prefix);const all=[];walk(root,"",all);return all.filter((k)=>!p||k.startsWith(p)).sort();};const files={};for(const rel of listFiles("")){try{const full=np.join(root,rel);if(nfs.statSync(full).size<=524288)files[rel]=nfs.readFileSync(full,"utf8");}catch{}}const fs={read:(p)=>{const[,full]=safe(p);try{return nfs.readFileSync(full,"utf8");}catch{return"";}},exists:(p)=>{const[,full]=safe(p);try{return nfs.statSync(full).isFile();}catch{return false;}},write:(p,c)=>{const[rel,full]=safe(p);const text=String(c);nfs.mkdirSync(np.dirname(full),{recursive:true});nfs.writeFileSync(full,text,"utf8");files[rel]=text;},remove:(p)=>{const[rel,full]=safe(p);try{nfs.rmSync(full,{force:true});}catch{}delete files[rel];},list:(prefix="")=>listFiles(prefix)};const AsyncFunction=Object.getPrototypeOf(async function(){}).constructor;(async()=>{try{const val=await new AsyncFunction("fs","files","console",process.argv[1])(fs,files,console);if(val!==undefined)console.log(String(val));}catch(err){console.error(String(err&&err.stack?err.stack:err));process.exitCode=1;}})();"#;

pub fn container_capabilities() -> Vec<ComputeCapability> {
    vec![
        ComputeCapability::WorkspaceFiles,
        ComputeCapability::Shell,
        ComputeCapability::CodeExec,
        ComputeCapability::Hydrate,
        ComputeCapability::Changes,
        ComputeCapability::Sleep,
    ]
}

pub fn is_shell_lang(language: &str) -> bool {
    matches!(
        language.trim().to_ascii_lowercase().as_str(),
        "shell" | "sh" | "bash" | "zsh"
    )
}

pub fn is_js_lang(language: &str) -> bool {
    matches!(
        language.trim().to_ascii_lowercase().as_str(),
        "" | "js" | "javascript" | "ts" | "typescript" | "nacho-script"
    )
}

pub fn shell_quote(raw: &str) -> String {
    format!("'{}'", raw.replace('\'', "'\\''"))
}

pub fn build_code_command(lang: &str, code: &str) -> String {
    if is_shell_lang(lang) {
        return code.to_owned();
    }
    if is_js_lang(lang) {
        return format!(
            "node -e {} -- {}",
            shell_quote(CONTAINER_JS_PRELUDE),
            shell_quote(code)
        );
    }
    if matches!(
        lang.trim().to_ascii_lowercase().as_str(),
        "py" | "python" | "python3"
    ) {
        return format!("python3 -c {}", shell_quote(code));
    }
    code.to_owned()
}

pub fn bind_compute_payload(session_id: &str, body_text: &str) -> Result<Payload, KernelError> {
    let mut value = if body_text.trim().is_empty() {
        json!({ "session_id": session_id })
    } else {
        serde_json::from_str::<Value>(body_text)
            .map_err(|err| KernelError::Serialization(err.to_string()))?
    };
    if let Some(obj) = value.as_object_mut() {
        if let Some(existing) = obj.get("session_id") {
            let valid = existing.as_str().is_some_and(|sid| sid == session_id);
            if !valid {
                return Err(KernelError::plugin(
                    "invalid_request",
                    format!("payload session_id does not match route session {session_id}"),
                ));
            }
        } else {
            obj.insert(
                "session_id".to_owned(),
                Value::String(session_id.to_owned()),
            );
        }
    }
    Payload::json(&value)
}

#[cfg(test)]
mod tests {
    use super::{bind_compute_payload, build_code_command, container_capabilities};
    use nacho_contracts::compute::ComputeCapability;
    use serde_json::Value;

    #[test]
    fn container_capabilities_omit_exec_stream() {
        let caps = container_capabilities();
        assert!(!caps.contains(&ComputeCapability::ExecStream));
        assert!(caps.contains(&ComputeCapability::WorkspaceFiles));
        assert!(caps.contains(&ComputeCapability::Shell));
        assert!(caps.contains(&ComputeCapability::CodeExec));
        assert!(caps.contains(&ComputeCapability::Hydrate));
        assert!(caps.contains(&ComputeCapability::Changes));
        assert!(caps.contains(&ComputeCapability::Sleep));
    }

    #[test]
    fn build_code_command_wraps_js_with_fs_files_console_prelude() {
        let cmd = build_code_command("js", "fs.write('a.txt', 'hi'); return fs.read('a.txt');");
        assert!(cmd.starts_with("node -e "));
        assert!(cmd.contains("AsyncFunction"));
        assert!(cmd.contains("\"fs\",\"files\",\"console\""));
        assert!(cmd.contains("fs.write("));
    }

    #[test]
    fn bind_compute_payload_enforces_route_session_id() {
        let empty = bind_compute_payload("s-1", "");
        assert!(empty.is_ok());
        let parsed: Value = empty
            .and_then(|p| p.parse_json())
            .unwrap_or(Value::Null);
        assert_eq!(parsed["session_id"], "s-1");

        let injected = bind_compute_payload("s-1", r#"{"tool_name":"read_file"}"#);
        let parsed: Value = injected
            .and_then(|p| p.parse_json())
            .unwrap_or(Value::Null);
        assert_eq!(parsed["session_id"], "s-1");

        let matching = bind_compute_payload("s-1", r#"{"session_id":"s-1","x":1}"#);
        let parsed: Value = matching
            .and_then(|p| p.parse_json())
            .unwrap_or(Value::Null);
        assert_eq!(parsed["session_id"], "s-1");

        let conflict = bind_compute_payload("s-1", r#"{"session_id":"s-2"}"#);
        assert!(
            conflict
                .err()
                .is_some_and(|err| err.to_string().contains("invalid_request"))
        );

        let wrong_type = bind_compute_payload("s-1", r#"{"session_id":123}"#);
        assert!(
            wrong_type
                .err()
                .is_some_and(|err| err.to_string().contains("invalid_request"))
        );
    }
}
