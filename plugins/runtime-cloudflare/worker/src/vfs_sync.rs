use std::collections::BTreeMap;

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
}
