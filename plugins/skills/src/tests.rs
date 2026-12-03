use std::fs;
use std::io;
use std::path::Path;

use tempfile::tempdir;

use crate::{discover, header};

fn put_skill(dir: &Path, name: &str, description: &str) -> io::Result<()> {
    let skill = dir.join(".agents/skills").join(name);
    fs::create_dir_all(&skill)?;
    fs::write(
        skill.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: {description}\n---\nbody not for the prompt"),
    )
}

#[test]
fn lists_only_valid_skills_in_name_order() -> io::Result<()> {
    let project = tempdir()?;
    let root = project.path().to_str().unwrap();
    assert_eq!(discover::section(root), None);
    put_skill(project.path(), "b", "Run the b test.")?;
    put_skill(project.path(), "a", ">-\n  Run the\n  a test.")?;
    put_skill(project.path(), "UPPER", "ignore this")?;
    put_skill(project.path(), "bad", "[not, a, description]")?;
    assert_eq!(
        discover::section(root).as_deref(),
        Some(
            "## Project skills\n- a: Run the a test. (.agents/skills/a/SKILL.md)\n- b: Run the b test. (.agents/skills/b/SKILL.md)"
        )
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn skips_symlinks_at_each_component() -> io::Result<()> {
    use std::os::unix::fs::symlink;

    let fixture = tempdir()?;
    put_skill(fixture.path(), "sample", "fixture")?;
    for component in [
        ".agents",
        ".agents/skills",
        ".agents/skills/sample",
        ".agents/skills/sample/SKILL.md",
    ] {
        let project = tempdir()?;
        let link = project.path().join(component);
        fs::create_dir_all(link.parent().unwrap())?;
        symlink(fixture.path().join(component), link)?;
        assert_eq!(discover::section(project.path().to_str().unwrap()), None);
    }
    Ok(())
}

#[test]
fn rejects_incomplete_or_oversized_headers_and_non_single_line_descriptions() {
    for data in [
        "no frontmatter".to_owned(),
        "---\nname: x\ndescription: yes\n".to_owned(),
        "---\nname: y\ndescription: hello\n---\n".to_owned(),
        format!("---\nname: x\ndescription: {}\n---\n", "a".repeat(513)),
        format!(
            "---\n# {}\nname: x\ndescription: hello\n---\n",
            "a".repeat(4096)
        ),
        "---\nname: x\ndescription: |-\n  a\n  b\n---\n".to_owned(),
    ] {
        assert_eq!(header::description(data.as_bytes(), "x"), None);
    }
}

#[test]
fn accepts_quoted_descriptions_without_examining_body_as_text() {
    let data = b"---\r\nname: x\r\ndescription: 'When: needed.'\r\n---\r\n\xff";
    assert_eq!(
        header::description(&data[..], "x").as_deref(),
        Some("When: needed.")
    );
}

#[test]
fn section_stays_bounded() -> io::Result<()> {
    let project = tempdir()?;
    for n in 0..100 {
        put_skill(project.path(), &format!("skill-{n}"), &"a".repeat(500))?;
    }
    let listing = discover::section(project.path().to_str().unwrap()).unwrap();
    assert!(listing.len() <= 8192);
    assert!(listing.lines().count() < 100);
    Ok(())
}
