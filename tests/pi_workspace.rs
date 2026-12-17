//! Tests for the pi role directory builder (`claw::pi_workspace`) and four-file workspace layer
//! (`claw::workspace`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use digital_avatar_rust::claw::{pi_workspace, workspace};
use tempfile::TempDir;

const SOUL: &str = "# SOUL\n\n你是暮云，说话温柔，喜欢在深夜读书。\n";
const IDENTITY: &str = "# IDENTITY\n\n- 名字：暮云\n- 气质：安静\n";
const AGENTS: &str = "# AGENTS\n\n- 你在直播间里，用短句说话。\n";
const USER: &str = "# USER\n\n和你说话的是直播间的观众。\n";

fn four_files() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("SOUL.md".to_string(), SOUL.to_string()),
        ("IDENTITY.md".to_string(), IDENTITY.to_string()),
        ("AGENTS.md".to_string(), AGENTS.to_string()),
        ("USER.md".to_string(), USER.to_string()),
    ])
}

/// Pure-Rust FIPS 180-4 SHA-256 for test assertions (avoids pulling extra crates).
fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes(chunk[i * 4..i * 4 + 4].try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        let vals = [a, b, c, d, e, f, g, hh];
        for (slot, delta) in h.iter_mut().zip(vals) {
            *slot = slot.wrapping_add(delta);
        }
    }

    let mut out = String::with_capacity(64);
    for word in h {
        out.push_str(&format!("{word:08x}"));
    }
    out
}

fn file_sha256(path: &Path) -> String {
    sha256_hex(&fs::read(path).expect("read file for sha256"))
}

fn snapshot_tree(root: &Path) -> BTreeMap<String, (String, SystemTime)> {
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<String, (String, SystemTime)>) {
        for entry in fs::read_dir(dir).expect("read_dir") {
            let entry = entry.expect("dir entry");
            let path = entry.path();
            if path.is_dir() {
                walk(base, &path, out);
            } else if path.is_file() {
                let rel = path
                    .strip_prefix(base)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                let mtime = fs::metadata(&path).unwrap().modified().unwrap();
                out.insert(rel, (file_sha256(&path), mtime));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

struct Fixture {
    _tmp: TempDir,
    sources: PathBuf,
    pi_root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let tmp = TempDir::new().expect("tempdir");
        let sources = tmp.path().join("workspaces");
        let pi_root = tmp.path().join("pi");
        workspace::write(&sources, "host-muyun", &four_files()).expect("seed host-muyun");
        Self {
            _tmp: tmp,
            sources,
            pi_root,
        }
    }

    fn build(&self, agent: &str) -> PathBuf {
        pi_workspace::build(&self.sources, agent, &self.pi_root).expect("pi_workspace::build")
    }
}

#[test]
fn sha256_helper_matches_nist_vectors() {
    assert_eq!(
        sha256_hex(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}

#[test]
fn role_directory_holds_generated_files_and_pi_subdirectories() {
    let fx = Fixture::new();
    let target = fx.build("host-muyun");

    assert_eq!(target, fx.pi_root.join("host-muyun"));
    assert!(target.is_dir());
    for name in ["SOUL.md", "IDENTITY.md", "USER.md", "SYSTEM.md", "AGENTS.md"] {
        assert!(target.join(name).is_file(), "missing {name}");
    }
    assert!(target.join("pi-home").is_dir());
    assert!(target.join("sessions").is_dir());

    let mut entries: Vec<String> = fs::read_dir(&target)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    entries.sort();
    assert_eq!(
        entries,
        vec![
            "AGENTS.md",
            "IDENTITY.md",
            "SOUL.md",
            "SYSTEM.md",
            "USER.md",
            "pi-home",
            "sessions",
        ]
    );
}

#[test]
fn soul_identity_and_user_are_copied_byte_for_byte() {
    let fx = Fixture::new();
    let target = fx.build("host-muyun");

    for name in ["SOUL.md", "IDENTITY.md", "USER.md"] {
        let src_bytes = fs::read(fx.sources.join("host-muyun").join(name)).unwrap();
        let dst_bytes = fs::read(target.join(name)).unwrap();
        assert_eq!(dst_bytes, src_bytes, "{name} should match source byte-for-byte");
    }
}

#[test]
fn system_md_is_soul_plus_two_newlines_plus_identity() {
    let fx = Fixture::new();
    let target = fx.build("host-muyun");
    let system = fs::read_to_string(target.join("SYSTEM.md")).unwrap();
    assert_eq!(system, format!("{}\n\n{}", SOUL.trim(), IDENTITY.trim()));
}

#[test]
fn agents_md_is_agents_plus_two_newlines_plus_user() {
    let fx = Fixture::new();
    let target = fx.build("host-muyun");
    let agents = fs::read_to_string(target.join("AGENTS.md")).unwrap();
    assert_eq!(agents, format!("{}\n\n{}", AGENTS.trim(), USER.trim()));
}

#[test]
fn joined_files_do_not_depend_on_source_trailing_newlines() {
    let fx = Fixture::new();
    let files = BTreeMap::from([
        ("SOUL.md".to_string(), "# SOUL\n\n性格".to_string()),
        ("IDENTITY.md".to_string(), "# IDENTITY\n\n名字".to_string()),
        ("AGENTS.md".to_string(), "# AGENTS\n\n规矩".to_string()),
        ("USER.md".to_string(), "# USER\n\n观众".to_string()),
    ]);
    workspace::write(&fx.sources, "host-no-newline", &files).unwrap();
    let target = fx.build("host-no-newline");

    assert_eq!(
        fs::read_to_string(target.join("SYSTEM.md")).unwrap(),
        "# SOUL\n\n性格\n\n# IDENTITY\n\n名字"
    );
    assert_eq!(
        fs::read_to_string(target.join("AGENTS.md")).unwrap(),
        "# AGENTS\n\n规矩\n\n# USER\n\n观众"
    );
}

#[test]
fn source_files_keep_their_sha256_after_build() {
    let fx = Fixture::new();
    let source_dir = fx.sources.join("host-muyun");
    let before: BTreeMap<&str, String> = workspace::FILES
        .iter()
        .map(|&name| (name, file_sha256(&source_dir.join(name))))
        .collect();
    let mut names_before: Vec<String> = fs::read_dir(&source_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names_before.sort();

    fx.build("host-muyun");

    let after: BTreeMap<&str, String> = workspace::FILES
        .iter()
        .map(|&name| (name, file_sha256(&source_dir.join(name))))
        .collect();
    let mut names_after: Vec<String> = fs::read_dir(&source_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names_after.sort();

    assert_eq!(after, before);
    assert_eq!(names_after, names_before);
}

#[test]
fn consecutive_builds_are_idempotent_in_sha256_and_mtime() {
    let fx = Fixture::new();
    let target = fx.build("host-muyun");
    let first = snapshot_tree(&target);
    assert_eq!(first.len(), 5);

    fx.build("host-muyun");
    let second = snapshot_tree(&target);
    assert_eq!(second, first);
}

#[test]
fn source_over_max_chars_is_truncated_to_20000() {
    let fx = Fixture::new();
    let long_soul = format!("# SOUL\n\n{}", "x".repeat(workspace::MAX_CHARS));
    let src_dir = fx.sources.join("host-long");
    fs::create_dir_all(&src_dir).unwrap();
    fs::write(src_dir.join("SOUL.md"), &long_soul).unwrap();
    fs::write(src_dir.join("IDENTITY.md"), IDENTITY).unwrap();
    fs::write(src_dir.join("AGENTS.md"), AGENTS).unwrap();
    fs::write(src_dir.join("USER.md"), USER).unwrap();

    let target = fx.build("host-long");
    assert_eq!(workspace::MAX_CHARS, 20_000);

    let soul_out = fs::read_to_string(target.join("SOUL.md")).unwrap();
    assert_eq!(soul_out.chars().count(), 20_000);
    assert_eq!(soul_out, workspace::truncate_chars(&long_soul, 20_000));

    let system_out = fs::read_to_string(target.join("SYSTEM.md")).unwrap();
    assert_eq!(system_out.chars().count(), 20_000);
}

#[test]
fn multibyte_utf8_source_over_max_chars_truncates_by_char_count() {
    let fx = Fixture::new();
    let long_user = format!("# USER\n\n{}", "暮".repeat(workspace::MAX_CHARS));
    let src_dir = fx.sources.join("host-long-cjk");
    fs::create_dir_all(&src_dir).unwrap();
    fs::write(src_dir.join("SOUL.md"), SOUL).unwrap();
    fs::write(src_dir.join("IDENTITY.md"), IDENTITY).unwrap();
    fs::write(src_dir.join("AGENTS.md"), AGENTS).unwrap();
    fs::write(src_dir.join("USER.md"), &long_user).unwrap();

    let target = fx.build("host-long-cjk");

    let user_out = fs::read_to_string(target.join("USER.md")).unwrap();
    assert_eq!(user_out.chars().count(), 20_000);
    assert_eq!(user_out, workspace::truncate_chars(&long_user, 20_000));

    let agents_out = fs::read_to_string(target.join("AGENTS.md")).unwrap();
    assert_eq!(agents_out.chars().count(), 20_000);
}

#[test]
fn role_with_only_agents_gets_no_invented_personality() {
    let fx = Fixture::new();
    workspace::ensure_role(&fx.sources, "role-search").unwrap();
    let target = fx.build("role-search");

    let mut files: Vec<String> = fs::read_dir(&target)
        .unwrap()
        .filter_map(|e| {
            let p = e.unwrap().path();
            p.is_file()
                .then(|| p.file_name().unwrap().to_string_lossy().into_owned())
        })
        .collect();
    files.sort();

    assert_eq!(files, vec!["AGENTS.md"]);
    assert_eq!(
        fs::read_to_string(target.join("AGENTS.md")).unwrap(),
        workspace::ROLE_AGENTS.trim()
    );
    assert!(!target.join("SYSTEM.md").exists());
    assert!(!target.join("SOUL.md").exists());
    assert!(target.join("pi-home").is_dir());
    assert!(target.join("sessions").is_dir());
}

#[test]
fn user_model_alone_becomes_agents_md() {
    let fx = Fixture::new();
    let files = BTreeMap::from([("USER.md".to_string(), USER.to_string())]);
    workspace::write(&fx.sources, "host-user-only", &files).unwrap();
    let target = fx.build("host-user-only");

    assert_eq!(
        fs::read_to_string(target.join("AGENTS.md")).unwrap(),
        USER.trim()
    );
    assert_eq!(fs::read(target.join("USER.md")).unwrap(), USER.as_bytes());
    assert!(!target.join("SYSTEM.md").exists());
}

#[test]
fn files_outside_the_four_are_not_copied() {
    let fx = Fixture::new();
    fs::write(fx.sources.join("host-muyun").join("NOTES.md"), "private").unwrap();
    let target = fx.build("host-muyun");

    assert!(!target.join("NOTES.md").exists());
    assert_eq!(fs::read(target.join("SOUL.md")).unwrap(), SOUL.as_bytes());
}

#[test]
fn each_agent_gets_its_own_directory_and_incremental_updates_work() {
    let fx = Fixture::new();
    let other = BTreeMap::from([
        ("SOUL.md".to_string(), "# SOUL\n\n另一个人\n".to_string()),
        ("AGENTS.md".to_string(), AGENTS.to_string()),
    ]);
    workspace::write(&fx.sources, "host-other", &other).unwrap();

    let one = fx.build("host-muyun");
    let two = fx.build("host-other");
    assert_ne!(one, two);
    assert_eq!(fs::read_to_string(one.join("SOUL.md")).unwrap(), SOUL);
    assert_eq!(
        fs::read_to_string(two.join("SOUL.md")).unwrap(),
        "# SOUL\n\n另一个人\n"
    );

    // Edit SOUL.md and rebuild: SOUL.md & SYSTEM.md update, AGENTS.md stays unchanged.
    let updated_soul = "# SOUL\n\n更新后的暮云。\n";
    let mut edited = four_files();
    edited.insert("SOUL.md".to_string(), updated_soul.to_string());
    workspace::write(&fx.sources, "host-muyun", &edited).unwrap();
    fx.build("host-muyun");

    assert_eq!(
        fs::read_to_string(one.join("SOUL.md")).unwrap(),
        updated_soul
    );
    assert_eq!(
        fs::read_to_string(one.join("SYSTEM.md")).unwrap(),
        format!("{}\n\n{}", updated_soul.trim(), IDENTITY.trim())
    );
    assert_eq!(
        fs::read_to_string(one.join("AGENTS.md")).unwrap(),
        format!("{}\n\n{}", AGENTS.trim(), USER.trim())
    );
}

#[test]
fn rejects_invalid_agent_names() {
    let fx = Fixture::new();
    for bad in ["", ".", "..", "../escape", "a/b"] {
        let err = pi_workspace::build(&fx.sources, bad, &fx.pi_root).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput, "bad agent: {bad:?}");
    }
}

#[test]
fn reuses_workspace_constants_and_owner_sync_helpers() {
    let mut covered: BTreeSet<&str> = BTreeSet::new();
    covered.extend(pi_workspace::COPIES);
    covered.extend(pi_workspace::SYSTEM_FILES);
    covered.extend(pi_workspace::AGENTS_FILES);
    let expected: BTreeSet<&str> = workspace::FILES.into_iter().collect();
    assert_eq!(covered, expected);
    assert_eq!(pi_workspace::DIRS, ["pi-home", "sessions"]);
    assert_eq!(pi_workspace::MAX_CHARS, workspace::MAX_CHARS);
    assert_eq!(workspace::MAX_CHARS, 20_000);

    let fx = Fixture::new();
    assert!(workspace::ensure_host(&fx.sources, "host-new", "小晴", "爱笑", "").unwrap());
    assert!(!workspace::ensure_host(&fx.sources, "host-new", "小晴", "爱笑", "").unwrap());
    workspace::sync_owner(&fx.sources, "host-new", "owner-new").unwrap();
    let owner_dir = fx.build("owner-new");
    let owner_agents = fs::read_to_string(owner_dir.join("AGENTS.md")).unwrap();
    assert!(owner_agents.contains("现在和你说话的是你的主人"));
    assert!(owner_agents.contains("和你说话的是你的主人"));
}
