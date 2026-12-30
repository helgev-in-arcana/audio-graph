use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};
use uuid::Uuid;

const LEDGER: &str = "compatibility/node-type-ids.csv";
// A trailing slash would follow a directory symlink even with symlink_metadata on Unix.
const FIXTURES: &str = "compatibility/fixtures";

pub fn check(root: &Path, base: &str) -> Result<()> {
    if base.is_empty() || base.starts_with('-') {
        bail!("a baseline commit is required");
    }
    validate_files(root)?;
    let revision = format!("{base}^{{commit}}");
    let commit = git(root, &["rev-parse", "--verify", &revision])?;
    let commit = std::str::from_utf8(&commit)?.trim();
    let previous = git(root, &["ls-tree", "--name-only", commit, "--", LEDGER])?;
    let previous = if previous.is_empty() {
        None
    } else {
        Some(git(root, &["show", &format!("{commit}:{LEDGER}")])?)
    };
    let current = std::fs::read(root.join(LEDGER)).context("reading the node type ledger")?;
    let entries = validate(&current, previous.as_deref())?;
    let checked = check_released_fixtures(root, commit)?;
    let active = entries.values().filter(|retired| !**retired).count();
    println!(
        "Node type ledger: {active} active, {} retired; {checked} released fixtures verified",
        entries.len() - active
    );
    Ok(())
}

fn is_release_tag(tag: &str) -> bool {
    let Some(version) = tag.strip_prefix('v') else {
        return false;
    };
    let core = version.split_once('-').map_or(version, |(core, _)| core);
    let parts: Vec<_> = core.split('.').collect();
    !tag.contains('/')
        && parts.len() == 3
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
}

fn check_released_fixtures(root: &Path, commit: &str) -> Result<usize> {
    if git(root, &["rev-parse", "--is-shallow-repository"])?.trim_ascii() != b"false" {
        bail!("checking released fixtures requires full history and release tags");
    }
    let tags = git(root, &["tag", "--merged", commit, "--list", "v[0-9]*"])?;
    let mut checked = BTreeSet::new();
    for tag in std::str::from_utf8(&tags)?
        .lines()
        .filter(|tag| is_release_tag(tag))
    {
        let fixtures = git(
            root,
            &[
                "ls-tree",
                "-r",
                "-z",
                "--format=%(objectname)%x09%(path)",
                &format!("refs/tags/{tag}"),
                "--",
                FIXTURES,
            ],
        )?;
        for entry in std::str::from_utf8(&fixtures)?.split_terminator('\0') {
            let (blob, name) = entry
                .split_once('\t')
                .context("invalid fixture tree entry")?;
            // A later tag may omit a path or carry different bytes at the same path.
            if !checked.insert((name.to_owned(), blob.to_owned())) {
                continue;
            }
            let expected = git(root, &["cat-file", "blob", blob])?;
            let actual = std::fs::read(root.join(name))
                .with_context(|| format!("reading fixture {name} released in {tag}"))?;
            if actual != expected {
                bail!("fixture released in {tag} changed: {name}; add a new fixture instead");
            }
        }
    }
    Ok(checked.len())
}

fn validate_files(root: &Path) -> Result<()> {
    let directory = root.join("compatibility");
    let metadata = std::fs::symlink_metadata(&directory)?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        bail!("compatibility records require a regular directory");
    }
    let metadata = std::fs::symlink_metadata(root.join(LEDGER))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        bail!("the node type ledger must be a regular file");
    }
    let fixtures = root.join(FIXTURES);
    match std::fs::symlink_metadata(&fixtures) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
        Ok(metadata) if !metadata.is_dir() => bail!("fixtures require a regular directory"),
        Ok(_) => {}
    }
    let mut pending = vec![fixtures];
    while let Some(path) = pending.pop() {
        let metadata = std::fs::symlink_metadata(&path)?;
        if metadata.file_type().is_symlink() {
            bail!(
                "compatibility fixture cannot be a symbolic link: {}",
                path.display()
            );
        }
        if metadata.is_dir() {
            for entry in std::fs::read_dir(path)? {
                pending.push(entry?.path());
            }
        } else if !metadata.is_file() {
            bail!(
                "compatibility fixture must be a regular file: {}",
                path.display()
            );
        }
    }
    Ok(())
}

fn git(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .context("running git for compatibility verification")?;
    if !output.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(output.stdout)
}

fn validate(bytes: &[u8], previous: Option<&[u8]>) -> Result<BTreeMap<Uuid, bool>> {
    if let Some(previous) = previous {
        parse(previous).context("baseline ledger is invalid")?;
        if !bytes.starts_with(previous) {
            bail!("the node type ledger is append-only; existing bytes cannot change");
        }
    }
    parse(bytes)
}

fn parse(bytes: &[u8]) -> Result<BTreeMap<Uuid, bool>> {
    let text = std::str::from_utf8(bytes).context("node type ledger must be UTF-8")?;
    if text.contains('\r') || !text.ends_with('\n') {
        bail!("node type ledger requires LF line endings and a final newline");
    }
    let mut lines = text.strip_suffix('\n').unwrap().split('\n');
    if lines.next() != Some("event,uuid") {
        bail!("node type ledger must begin with event,uuid without a BOM");
    }
    let mut entries = BTreeMap::new();
    for (index, line) in lines.enumerate() {
        let line_number = index + 2;
        let Some((event, id)) = line.split_once(',') else {
            bail!("ledger line {line_number}: expected event,uuid");
        };
        let uuid = Uuid::parse_str(id)
            .with_context(|| format!("ledger line {line_number}: invalid UUID"))?;
        if uuid.is_nil() || uuid.hyphenated().to_string() != id {
            bail!("ledger line {line_number}: use a non-nil lowercase hyphenated UUID");
        }
        match event {
            "register" => {
                if entries.insert(uuid, false).is_some() {
                    bail!("ledger line {line_number}: UUID is already registered: {uuid}");
                }
            }
            "retire" => match entries.get_mut(&uuid) {
                Some(retired) if !*retired => *retired = true,
                _ => bail!("ledger line {line_number}: UUID is not active: {uuid}"),
            },
            _ => bail!("ledger line {line_number}: unknown event {event}"),
        }
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    const B: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";

    fn ledger(events: &[(&str, &str)]) -> String {
        let mut text = String::from("event,uuid\n");
        for (event, id) in events {
            text.push_str(&format!("{event},{id}\n"));
        }
        text
    }

    /// Retirement reserves an identity permanently while allowing unrelated registrations.
    #[test]
    fn registrations_can_only_progress_to_retirement() {
        let before = ledger(&[("register", A)]);
        let after = ledger(&[("register", A), ("retire", A), ("register", B)]);
        let entries = validate(after.as_bytes(), Some(before.as_bytes())).unwrap();
        assert_eq!(entries.get(&Uuid::parse_str(A).unwrap()), Some(&true));
        assert_eq!(entries.get(&Uuid::parse_str(B).unwrap()), Some(&false));
        for invalid in [
            ledger(&[("register", A), ("register", A)]),
            ledger(&[("register", A), ("retire", A), ("register", A)]),
            ledger(&[("retire", A)]),
            ledger(&[("register", A), ("retire", A), ("retire", A)]),
        ] {
            assert!(parse(invalid.as_bytes()).is_err(), "{invalid}");
        }
    }

    /// A proposed ledger cannot erase, rewrite or reorder its baseline.
    #[test]
    fn prior_bytes_are_immutable() {
        let before = ledger(&[("register", A), ("register", B)]);
        assert!(validate(before.as_bytes(), Some(before.as_bytes())).is_ok());
        assert!(validate(before.as_bytes(), None).is_ok());
        for invalid in [
            ledger(&[("register", A)]),
            ledger(&[("register", B), ("register", A)]),
            ledger(&[("register", A), ("retire", A)]),
        ] {
            assert!(validate(invalid.as_bytes(), Some(before.as_bytes())).is_err());
        }
    }

    /// One canonical encoding makes byte-prefix verification independent of CSV formatting.
    #[test]
    fn malformed_events_and_encodings_are_refused() {
        let valid = ledger(&[("register", A)]);
        for invalid in [
            valid.replace('\n', "\r\n"),
            valid.trim_end().to_owned(),
            format!("\u{feff}{valid}"),
            format!("{valid}\n"),
            valid.replace(A, &A.to_uppercase()),
            ledger(&[("create", A)]),
            ledger(&[("register", "00000000-0000-0000-0000-000000000000")]),
            format!("{valid}register,{B},extra\n"),
            format!("{valid}register,\"{B}\"\n"),
        ] {
            assert!(parse(invalid.as_bytes()).is_err(), "{invalid}");
        }
        assert!(validate(valid.as_bytes(), Some(b"not a baseline")).is_err());
    }

    /// Release tags cover both final and prerelease builds with a three-part version.
    #[test]
    fn release_tag_names_match_the_release_workflow() {
        for tag in ["v0.2.0-beta", "v0.1.5-alpha-test", "v12.10.123"] {
            assert!(is_release_tag(tag), "{tag}");
        }
        for tag in [
            "v0.2",
            "0.2.0",
            "v1..3",
            "v1.2.3.4",
            "v1.2.3dev",
            "v1.2.3-a/b",
        ] {
            assert!(!is_release_tag(tag), "{tag}");
        }
    }

    fn record(root: &Path) {
        git(root, &["add", "--", "compatibility"]).unwrap();
        git(
            root,
            &["commit", "--no-gpg-sign", "-q", "-m", "Record fixtures"],
        )
        .unwrap();
    }

    #[track_caller]
    fn assert_rejected(root: &Path, reason: &str) {
        let error = check(root, "HEAD").unwrap_err();
        assert!(error.to_string().contains(reason), "{error:#}");
    }

    /// The ledger is append-only even while untagged fixtures are still editable.
    #[test]
    fn only_reachable_releases_freeze_fixtures() {
        let temporary = std::env::temp_dir();
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = temporary.join(format!(
            "audio-graph-ledger-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(root.join(FIXTURES)).unwrap();
        let initial = ledger(&[("register", A)]);
        std::fs::write(root.join(LEDGER), &initial).unwrap();
        let fixture = root.join(FIXTURES).join("v1.json");
        let original = b"{\"version\":1}\n";
        std::fs::write(&fixture, original).unwrap();
        git(&root, &["init", "-q"]).unwrap();
        git(&root, &["config", "user.name", "Compatibility Test"]).unwrap();
        git(&root, &["config", "user.email", "test@example.invalid"]).unwrap();
        git(&root, &["config", "tag.gpgSign", "false"]).unwrap();
        record(&root);
        std::fs::write(root.join(LEDGER), ledger(&[("register", B)])).unwrap();
        assert_rejected(&root, "append-only");
        std::fs::write(root.join(LEDGER), ledger(&[("register", A), ("retire", A)])).unwrap();
        std::fs::write(&fixture, b"draft").unwrap();
        check(&root, "HEAD").unwrap();
        git(&root, &["tag", "v0.2-preview"]).unwrap();
        std::fs::remove_file(&fixture).unwrap();
        check(&root, "HEAD").unwrap();

        git(&root, &["tag", "-a", "v0.2.0-beta", "-m", "Beta"]).unwrap();
        assert_rejected(&root, "v0.2.0-beta");
        std::fs::write(&fixture, b"{\"version\":2}\n").unwrap();
        assert_rejected(&root, "v1.json");
        std::fs::write(&fixture, original).unwrap();

        let next = root.join(FIXTURES).join("v2.json");
        std::fs::write(&next, b"second").unwrap();
        record(&root);
        std::fs::write(&next, b"draft").unwrap();
        check(&root, "HEAD").unwrap();
        git(&root, &["tag", "v0.2.0"]).unwrap();
        check(&root, "HEAD^").unwrap();
        assert_rejected(&root, "v2.json");
        std::fs::write(&next, b"second").unwrap();
        assert_eq!(check_released_fixtures(&root, "HEAD").unwrap(), 2);

        std::fs::remove_file(&fixture).unwrap();
        record(&root);
        git(&root, &["tag", "v0.2.1"]).unwrap();
        assert_rejected(&root, "v1.json");
        assert!(check(&root, "missing-baseline").is_err());
        std::fs::remove_file(&next).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join(LEDGER), &fixture).unwrap();
            assert!(validate_files(&root).is_err());
            std::fs::remove_file(&fixture).unwrap();
        }
        std::fs::remove_dir(root.join(FIXTURES)).unwrap();
        #[cfg(unix)]
        {
            let target = root.join("empty");
            std::fs::create_dir(&target).unwrap();
            std::os::unix::fs::symlink(&target, root.join(FIXTURES)).unwrap();
            assert!(validate_files(&root).is_err());
            std::fs::remove_file(root.join(FIXTURES)).unwrap();
        }
        std::fs::write(root.join(FIXTURES), b"not a directory").unwrap();
        assert!(validate_files(&root).is_err());
        assert!(root.is_absolute() && root.starts_with(&temporary));
        let _ = std::fs::remove_dir_all(root);
    }
}
