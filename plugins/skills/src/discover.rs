use std::collections::BTreeMap;
use std::fs::{self, DirEntry, File};
use std::path::Path;

use crate::header;

const MAX_ENTRIES: usize = 64;
const MAX_SECTION_BYTES: usize = 8192;

pub(crate) fn section(root: &str) -> Option<String> {
    let agents = Path::new(root).join(".agents");
    let skills = agents.join("skills");
    if !fs::symlink_metadata(agents).ok()?.is_dir() || !fs::symlink_metadata(&skills).ok()?.is_dir()
    {
        return None;
    }
    let summaries: BTreeMap<_, _> = fs::read_dir(skills)
        .ok()?
        .take(MAX_ENTRIES)
        .flatten()
        .filter_map(summary)
        .collect();
    if summaries.is_empty() {
        return None;
    }
    let mut section = String::from("## Project skills");
    for (name, description) in summaries {
        let line = format!("\n- {name}: {description} (.agents/skills/{name}/SKILL.md)");
        if section.len() + line.len() > MAX_SECTION_BYTES {
            break;
        }
        section.push_str(&line);
    }
    Some(section)
}

fn summary(entry: DirEntry) -> Option<(String, String)> {
    let name = entry.file_name().into_string().ok()?;
    if !header::valid_name(&name) || !entry.file_type().ok()?.is_dir() {
        return None;
    }
    let path = entry.path().join("SKILL.md");
    if !fs::symlink_metadata(&path).ok()?.is_file() {
        return None;
    }
    let description = header::description(File::open(path).ok()?, &name)?;
    Some((name, description))
}
