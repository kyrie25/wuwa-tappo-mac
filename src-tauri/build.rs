fn valid_u64_component(value: &str) -> bool {
    !value.is_empty()
        && value.bytes().all(|b| b.is_ascii_digit())
        && (value.len() == 1 || !value.starts_with('0'))
        && value.parse::<u64>().is_ok()
}

fn valid_prerelease(value: &str) -> bool {
    let Some((label, number)) = value.split_once('.') else {
        return false;
    };
    !label.is_empty()
        && label.as_bytes()[0].is_ascii_lowercase()
        && !label.ends_with('-')
        && label
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && valid_u64_component(number)
}

fn main() {
    println!("cargo:rerun-if-env-changed=WUWA_FORK_VERSION");
    if let Ok(tag) = std::env::var("WUWA_FORK_VERSION") {
        let prefix = format!("v{}-mac.", env!("CARGO_PKG_VERSION"));
        let rest = tag
            .strip_prefix(&prefix)
            .expect("Fork tag must match the official resource version");
        let (revision, prerelease) = match rest.split_once('-') {
            Some((rev, pre)) => (rev, Some(pre)),
            None => (rest, None),
        };
        assert!(valid_u64_component(revision), "Invalid fork revision");
        if let Some(pre) = prerelease {
            assert!(valid_prerelease(pre), "Invalid fork prerelease suffix");
        }
        println!("cargo:rustc-env=WUWA_FORK_VERSION={tag}");
    }
    tauri_build::build()
}
