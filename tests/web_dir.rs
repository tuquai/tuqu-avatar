//! The pages and the Python tools come from this repo, not from the data given with `--repo-dir`.

use std::path::{Path, PathBuf};

use digital_avatar_rust::config::Paths;

#[test]
fn pages_are_served_from_this_repo_unless_web_dir_says_otherwise() {
    let own = Path::new(env!("CARGO_MANIFEST_DIR")).join("web");
    assert!(own.join("live.html").is_file(), "web/ is part of this repo");

    unsafe { std::env::remove_var("WEB_DIR") };
    let paths = Paths::from_repo_root(PathBuf::from("/srv/avatar-data"));
    assert_eq!(paths.web_dir, own);
    let code = Path::new(env!("CARGO_MANIFEST_DIR"));
    assert_eq!(paths.code_root, code, "the Python code is this repo's");
    assert_eq!(paths.tools_dir, code.join("tools"));
    assert!(paths.tools_dir.join("ditto_register.py").is_file());
    assert_eq!(paths.avatars_dir, PathBuf::from("/srv/avatar-data/LiveTalking/data/avatars"), "the data stays where --repo-dir says");

    unsafe { std::env::set_var("WEB_DIR", "/srv/other-web") };
    let paths = Paths::from_repo_root(PathBuf::from("/srv/avatar-data"));
    unsafe { std::env::remove_var("WEB_DIR") };
    assert_eq!(paths.web_dir, PathBuf::from("/srv/other-web"));
}
