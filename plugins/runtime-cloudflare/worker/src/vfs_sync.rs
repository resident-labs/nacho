use std::collections::BTreeMap;

pub const SYNC_CHUNK_MAX_FILES: usize = 100;
pub const SYNC_CHUNK_MAX_BYTES: usize = 512 * 1024;

pub fn content_hash(text: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

pub fn dirty_workspace_delta(
    workspace_files: &BTreeMap<String, String>,
    synced_hashes: &BTreeMap<String, u64>,
) -> BTreeMap<String, String> {
    workspace_files
        .iter()
        .filter(|(k, v)| synced_hashes.get(*k) != Some(&content_hash(v)))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

pub fn chunk_workspace_files(
    files: &BTreeMap<String, String>,
    max_files: usize,
    max_bytes: usize,
) -> Vec<BTreeMap<String, String>> {
    let mut chunks = Vec::new();
    let mut current = BTreeMap::new();
    let mut current_bytes = 0_usize;
    let file_limit = max_files.max(1);
    for (path, content) in files {
        let entry_bytes = path.len() + content.len();
        if !current.is_empty()
            && (current.len() >= file_limit || current_bytes + entry_bytes > max_bytes)
        {
            chunks.push(std::mem::take(&mut current));
            current_bytes = 0;
        }
        current_bytes += entry_bytes;
        current.insert(path.clone(), content.clone());
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dirty_workspace_delta_detects_post_promotion_edits_and_new_files() {
        let mut synced = BTreeMap::new();
        synced.insert("a.py".to_owned(), content_hash("x = 1\n"));
        synced.insert("b.py".to_owned(), content_hash("y = 2\n"));

        let mut workspace = BTreeMap::new();
        workspace.insert("a.py".to_owned(), "x = 1\n".to_owned());
        workspace.insert("b.py".to_owned(), "y = 99\n".to_owned());
        workspace.insert("c.py".to_owned(), "z = 3\n".to_owned());

        let delta = dirty_workspace_delta(&workspace, &synced);
        assert_eq!(delta.len(), 2);
        assert!(!delta.contains_key("a.py"));
        assert_eq!(delta.get("b.py").map(String::as_str), Some("y = 99\n"));
        assert_eq!(delta.get("c.py").map(String::as_str), Some("z = 3\n"));
    }

    #[test]
    fn chunk_workspace_files_splits_by_file_count_and_byte_budget() {
        let mut files = BTreeMap::new();
        files.insert("a.py".to_owned(), "12345".to_owned());
        files.insert("b.py".to_owned(), "12345".to_owned());
        files.insert("c.py".to_owned(), "12345678901234567890".to_owned());
        files.insert("d.py".to_owned(), "1".to_owned());

        let by_count = chunk_workspace_files(&files, 2, 1024);
        assert_eq!(by_count.len(), 2);
        assert_eq!(by_count[0].len(), 2);
        assert_eq!(by_count[1].len(), 2);

        let by_bytes = chunk_workspace_files(&files, 100, 20);
        assert_eq!(by_bytes.len(), 3);
        assert_eq!(by_bytes[0].len(), 2);
        assert_eq!(by_bytes[1].len(), 1);
        assert!(by_bytes[1].contains_key("c.py"));
        assert_eq!(by_bytes[2].len(), 1);
        assert!(by_bytes[2].contains_key("d.py"));
    }
}
