use std::sync::LazyLock;

const HTML: &str = "text/html; charset=utf-8";
const JS: &str = "text/javascript; charset=utf-8";
const CSS: &str = "text/css; charset=utf-8";
const PNG: &str = "image/png";
const WEBP: &str = "image/webp";

pub struct WebAsset {
    pub path: &'static str,
    pub content_type: &'static str,
    pub bytes: &'static [u8],
    pub etag: String,
}

macro_rules! embed {
    ($path:literal, $content_type:expr) => {
        (
            $path,
            $content_type,
            include_bytes!(concat!("../web/", $path)).as_slice(),
        )
    };
}

const FILES: [(&str, &str, &[u8]); 22] = [
    embed!("index.html", HTML),
    embed!("styles.css", CSS),
    embed!("app.js", JS),
    embed!("transport.js", JS),
    embed!("state.js", JS),
    embed!("theme.js", JS),
    embed!("icons.js", JS),
    embed!("markdown.js", JS),
    embed!("keybindings.js", JS),
    embed!("mobile.js", JS),
    embed!("render/h.js", JS),
    embed!("render/index.js", JS),
    embed!("render/layout.js", JS),
    embed!("render/content.js", JS),
    embed!("render/file-preview.js", JS),
    embed!("render/controls.js", JS),
    embed!("render/dropdown.js", JS),
    embed!("render/dropdown-fuzzy.js", JS),
    embed!("render/composer.js", JS),
    embed!("render/suggest.js", JS),
    embed!("render/overlays.js", JS),
    (
        "assets/nacho-logo.png",
        PNG,
        include_bytes!("../../../assets/nacho-logo.png").as_slice(),
    ),
    (
        "assets/nacho-spinner.webp",
        WEBP,
        include_bytes!("../../../assets/nacho-spinner.webp").as_slice(),
    ),
];

static ASSETS: LazyLock<Vec<WebAsset>> = LazyLock::new(|| {
    FILES
        .iter()
        .map(|&(path, content_type, bytes)| WebAsset {
            path,
            content_type,
            bytes,
            etag: format!("\"{:016x}\"", fnv1a(bytes)),
        })
        .collect()
});

fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

pub fn asset(path: &str) -> Option<&'static WebAsset> {
    let path = path.trim_start_matches('/');
    let path = if path.is_empty() { "index.html" } else { path };
    ASSETS.iter().find(|asset| asset.path == path)
}

pub fn assets() -> &'static [WebAsset] {
    &ASSETS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_is_served_for_the_root_path() {
        let index = asset("/").unwrap();
        assert_eq!(index.path, "index.html");
        assert_eq!(index.content_type, HTML);
        assert!(
            std::str::from_utf8(index.bytes)
                .unwrap()
                .contains("nacho-root")
        );
    }

    #[test]
    fn modules_and_bundled_images_resolve_with_types() {
        assert_eq!(asset("app.js").unwrap().content_type, JS);
        assert_eq!(asset("/render/layout.js").unwrap().content_type, JS);
        assert_eq!(asset("styles.css").unwrap().content_type, CSS);
        assert_eq!(asset("assets/nacho-logo.png").unwrap().content_type, PNG);
        assert_eq!(
            asset("assets/nacho-spinner.webp").unwrap().content_type,
            WEBP
        );
    }

    #[test]
    fn unknown_and_traversal_paths_are_missing() {
        assert!(asset("../Cargo.toml").is_none());
        assert!(asset("tests/fake-dom.js").is_none());
        assert!(asset("tsconfig.json").is_none());
        assert!(asset("nope.js").is_none());
    }

    #[test]
    fn etags_are_quoted_and_distinct() {
        let app = &asset("app.js").unwrap().etag;
        let css = &asset("styles.css").unwrap().etag;
        assert!(app.starts_with('"') && app.ends_with('"'));
        assert_eq!(app.len(), 18);
        assert_ne!(app, css);
    }

    #[test]
    fn every_module_import_is_embedded() {
        for entry in assets() {
            if !entry.path.ends_with(".js") && !entry.path.ends_with(".html") {
                continue;
            }
            let source = std::str::from_utf8(entry.bytes).unwrap();
            let dir = entry.path.rsplit_once('/').map_or("", |(dir, _)| dir);
            for spec in source.split("from \"").skip(1) {
                let spec = spec.split('"').next().unwrap();
                let resolved = resolve(dir, spec);
                assert!(
                    asset(&resolved).is_some(),
                    "{} imports missing {resolved}",
                    entry.path
                );
            }
        }
    }

    fn resolve(dir: &str, spec: &str) -> String {
        let mut parts: Vec<&str> = dir.split('/').filter(|part| !part.is_empty()).collect();
        for segment in spec.split('/') {
            match segment {
                "." => {}
                ".." => {
                    parts.pop();
                }
                other => parts.push(other),
            }
        }
        let joined = parts.join("/");
        joined.strip_prefix("web/").unwrap_or(&joined).to_owned()
    }
}
