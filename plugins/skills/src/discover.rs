use std::collections::BTreeMap;
use std::fs::File;
use std::os::fd::{AsFd, OwnedFd};

use rustix::fs::{AtFlags, CWD, Dir, FileType, Mode, OFlags, openat, statat};

use crate::header;

const MAX_ENTRIES: usize = 64;
const MAX_SECTION_BYTES: usize = 8192;

pub(crate) fn section(root: &str) -> Option<String> {
    let root = directory(CWD, root)?;
    let agents = directory(root, ".agents")?;
    let skills = directory(agents, "skills")?;
    let entries = Dir::read_from(&skills).ok()?;
    let mut summaries = BTreeMap::new();
    for entry in entries
        .flatten()
        .filter(|entry| !matches!(entry.file_name().to_bytes(), b"." | b".."))
        .take(MAX_ENTRIES)
    {
        let Ok(name) = entry.file_name().to_str() else {
            continue;
        };
        if header::valid_name(name)
            && let Some(description) = description(&skills, name)
        {
            summaries.insert(name.to_owned(), description);
        }
    }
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

fn directory(parent: impl AsFd, name: &str) -> Option<OwnedFd> {
    openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .ok()
}

fn description(skills: &OwnedFd, name: &str) -> Option<String> {
    let dir = directory(skills, name)?;
    let stat = statat(&dir, "SKILL.md", AtFlags::SYMLINK_NOFOLLOW).ok()?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return None;
    }
    let flags =
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC;
    let file = File::from(openat(dir, "SKILL.md", flags, Mode::empty()).ok()?);
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    header::description(file, name)
}
