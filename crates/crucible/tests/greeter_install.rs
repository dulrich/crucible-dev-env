//! Runs the real `scripts/greeter-install.sh` with `sh` against a scratch tree through
//! `--dest-root`, with stub binaries that answer `--build`, in two variants: the checkout script
//! (guard path `scripts/greeter-install.sh`, beside `lib/build-id.sh`; its build id is `unknown`
//! outside git, enforced by `GIT_CEILING_DIRECTORIES`) and the deploy's generated
//! `cde-greeter-install` (from `scripts/lib/gen-installed.sh`, stamped with a fixed id). Every case
//! runs against both.
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::UNIX_EPOCH;

const FILES: [&str; 6] = [
    "crucible",
    "cde-login",
    "stock.png",
    "dist/systemd/cde-login.service",
    "dist/pam.d/cde-login",
    "dist/pam.d/cde-login-greeter",
];

/// The 40-hex id the Generated variant's installer is stamped with.
const FAKE_ID: &str = "0123456789abcdef0123456789abcdef01234567";

#[derive(Clone, Copy, Debug)]
enum Variant {
    /// The checkout script beside `lib/build-id.sh`; outside git its build id is `unknown`.
    Source,
    /// The deploy's generated `cde-greeter-install`, stamped with `FAKE_ID`.
    Generated,
}

const VARIANTS: [Variant; 2] = [Variant::Source, Variant::Generated];

impl Variant {
    fn id(self) -> &'static str {
        match self {
            Variant::Source => "unknown",
            Variant::Generated => FAKE_ID,
        }
    }
}

struct Tree {
    root: PathBuf,
    /// Where the installer and its payload live.
    scripts: PathBuf,
    installer: PathBuf,
    id: &'static str,
}

/// `sh` child with git discovery fenced off above the scratch tree.
fn sh(root: &Path) -> Command {
    let mut c = Command::new("sh");
    c.env("GIT_CEILING_DIRECTORIES", root.parent().unwrap());
    c
}

impl Tree {
    /// A scratch tree with the installer, its helper (Source) and a full payload whose stubs print
    /// the variant's id; `dest/opt/cde` exists.
    fn new(name: &str, v: Variant) -> Tree {
        let root = std::env::temp_dir().join(format!("cde-gi-{name}-{v:?}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let id = v.id();
        let (scripts, installer) = match v {
            Variant::Source => {
                let scripts = root.join("scripts");
                fs::create_dir_all(scripts.join("lib")).unwrap();
                fs::copy(
                    repo.join("scripts/greeter-install.sh"),
                    scripts.join("greeter-install.sh"),
                )
                .unwrap();
                fs::copy(
                    repo.join("scripts/lib/build-id.sh"),
                    scripts.join("lib/build-id.sh"),
                )
                .unwrap();
                let i = scripts.join("greeter-install.sh");
                (scripts, i)
            }
            Variant::Generated => {
                fs::create_dir_all(&root).unwrap();
                let i = root.join("cde-greeter-install");
                let out = sh(&root)
                    .args([
                        "-c",
                        ". \"$1\"; gen_installed \"$2\" cde-greeter-install \"$3\" \"$4\"",
                        "sh",
                    ])
                    .arg(repo.join("scripts/lib/gen-installed.sh"))
                    .arg(repo.join("scripts/greeter-install.sh"))
                    .arg(FAKE_ID)
                    .arg(&i)
                    .output()
                    .expect("spawn sh");
                assert!(out.status.success(), "gen_installed: {}", text(&out));
                (root.clone(), i)
            }
        };
        for f in FILES {
            let p = scripts.join(f);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            if f == "crucible" || f == "cde-login" {
                write_exec(&p, &format!("#!/bin/sh\n# {f}\necho {id}\n"));
            } else {
                fs::write(&p, format!("payload {f}\n")).unwrap();
            }
        }
        fs::create_dir_all(root.join("dest/opt/cde")).unwrap();
        Tree {
            root,
            scripts,
            installer,
            id,
        }
    }

    fn dest(&self) -> PathBuf {
        self.root.join("dest")
    }

    fn run(&self, args: &[&str]) -> Output {
        sh(&self.root)
            .arg(&self.installer)
            .arg("--dest-root")
            .arg(self.dest())
            .args(args)
            .output()
            .expect("spawn sh")
    }

    /// Every file under dest with its mtime (ns) and bytes, for before/after comparison.
    fn snapshot(&self) -> Vec<(PathBuf, u128, Vec<u8>)> {
        fn walk(dir: &Path, out: &mut Vec<(PathBuf, u128, Vec<u8>)>) {
            let mut ents: Vec<_> = fs::read_dir(dir)
                .unwrap()
                .map(|e| e.unwrap().path())
                .collect();
            ents.sort();
            for p in ents {
                if p.is_dir() {
                    walk(&p, out);
                } else {
                    let m = fs::metadata(&p).unwrap().modified().unwrap();
                    let ns = m.duration_since(UNIX_EPOCH).unwrap().as_nanos();
                    out.push((p.clone(), ns, fs::read(&p).unwrap()));
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.dest(), &mut out);
        out
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

fn write_exec(p: &Path, body: &str) {
    fs::write(p, body).unwrap();
    fs::set_permissions(p, fs::Permissions::from_mode(0o755)).unwrap();
}

fn mode(p: &Path) -> u32 {
    fs::metadata(p).unwrap().permissions().mode() & 0o777
}

fn each_variant(case: fn(Variant)) {
    for v in VARIANTS {
        case(v);
    }
}

#[test]
fn first_install_creates_leaf_dirs_and_second_run_changes_nothing() {
    each_variant(|v| {
        let t = Tree::new("first", v);
        let d = t.dest();
        let out = t.run(&[]);
        assert_eq!(out.status.code(), Some(0), "{v:?}: {}", text(&out));
        assert!(text(&out).contains("systemctl restart cde-login.service"));
        for (rel, m) in [
            ("opt/cde/bin/crucible", 0o755),
            ("opt/cde/bin/cde-login", 0o755),
            ("opt/cde/share/backgrounds/stock.png", 0o644),
            ("etc/systemd/system/cde-login.service", 0o644),
            ("etc/pam.d/cde-login", 0o644),
            ("etc/pam.d/cde-login-greeter", 0o644),
        ] {
            assert!(d.join(rel).is_file(), "{v:?}: {rel} missing");
            assert_eq!(mode(&d.join(rel)), m, "{v:?}: {rel} mode");
        }
        assert!(
            !d.join("opt/cde/bin/crucible.prev").exists(),
            "no prev on a first install"
        );
        let before = t.snapshot();
        let out = t.run(&[]);
        assert_eq!(out.status.code(), Some(0), "{v:?}: {}", text(&out));
        assert!(text(&out).contains("nothing to do"), "{}", text(&out));
        assert!(!text(&out).contains("restart"), "{}", text(&out));
        assert_eq!(t.snapshot(), before, "{v:?}: second run changed files");
        assert!(!d.join("opt/cde/bin/crucible.prev").exists());
        assert!(!d.join("opt/cde/bin/cde-login.prev").exists());
    });
}

#[test]
fn build_flag_prints_the_variants_id() {
    each_variant(|v| {
        let t = Tree::new("build", v);
        let out = sh(&t.root)
            .arg(&t.installer)
            .arg("--build")
            .output()
            .expect("spawn sh");
        assert_eq!(out.status.code(), Some(0), "{v:?}: {}", text(&out));
        assert_eq!(text(&out).trim(), t.id, "{v:?}");
    });
}

#[test]
fn missing_source_or_wrong_build_id_refuses_before_writing() {
    each_variant(|v| {
        let t = Tree::new("missing", v);
        fs::remove_file(t.scripts.join("dist/pam.d/cde-login-greeter")).unwrap();
        let out = t.run(&[]);
        assert_eq!(out.status.code(), Some(1), "{v:?}: {}", text(&out));
        assert!(
            text(&out).contains("greeter-install: missing staged file"),
            "{}",
            text(&out)
        );
        assert_eq!(t.snapshot(), Vec::new(), "wrote before refusing");

        let t = Tree::new("badid", v);
        write_exec(&t.scripts.join("cde-login"), "#!/bin/sh\necho not-the-id\n");
        let out = t.run(&[]);
        assert_eq!(out.status.code(), Some(1), "{v:?}: {}", text(&out));
        assert!(
            text(&out).contains("--build printed 'not-the-id'"),
            "{}",
            text(&out)
        );
        assert_eq!(t.snapshot(), Vec::new(), "wrote before refusing");
        assert!(!t.dest().join("opt/cde/bin").exists());
    });
}

fn stub(id: &str) -> String {
    format!("#!/bin/sh\necho {id}\n")
}

/// Live `new` stubs and `.prev` stubs printing `prev_ids` (crucible, cde-login), all 0755.
fn rollback_fixture(t: &Tree, prev_ids: [&str; 2]) -> PathBuf {
    let bin = t.dest().join("opt/cde/bin");
    fs::create_dir_all(&bin).unwrap();
    for (n, pid) in ["crucible", "cde-login"].into_iter().zip(prev_ids) {
        write_exec(&bin.join(n), &stub("new-build"));
        write_exec(&bin.join(format!("{n}.prev")), &stub(pid));
    }
    bin
}

#[test]
fn rollback_restores_the_previous_pair_and_keeps_prev() {
    each_variant(|v| {
        let t = Tree::new("rollback", v);
        let bin = rollback_fixture(&t, ["old-build", "old-build"]);
        let out = t.run(&["--rollback"]);
        assert_eq!(out.status.code(), Some(0), "{v:?}: {}", text(&out));
        for n in ["crucible", "cde-login"] {
            assert_eq!(fs::read_to_string(bin.join(n)).unwrap(), stub("old-build"));
            assert_eq!(
                fs::read_to_string(bin.join(format!("{n}.prev"))).unwrap(),
                stub("old-build")
            );
            assert_eq!(mode(&bin.join(n)), 0o755);
        }
        // One .prev missing: refuse before touching anything.
        write_exec(&bin.join("crucible"), "#!/bin/sh\necho newer\n");
        fs::remove_file(bin.join("cde-login.prev")).unwrap();
        let out = t.run(&["--rollback"]);
        assert_eq!(out.status.code(), Some(1), "{v:?}: {}", text(&out));
        assert!(text(&out).contains("is missing"), "{}", text(&out));
        assert_eq!(
            fs::read_to_string(bin.join("crucible")).unwrap(),
            "#!/bin/sh\necho newer\n"
        );
    });
}

#[test]
fn rollback_refuses_a_mismatched_or_unusable_pair_untouched() {
    each_variant(|v| {
        let t = Tree::new("mismatch", v);
        let bin = rollback_fixture(&t, ["old-a", "old-b"]);
        let before = t.snapshot();
        let out = t.run(&["--rollback"]);
        assert_eq!(out.status.code(), Some(1), "{v:?}: {}", text(&out));
        let msg = text(&out);
        assert!(
            msg.contains("greeter-install:")
                && msg.contains("old-a")
                && msg.contains("old-b")
                && msg.contains("not one build")
                && msg.contains("(nothing was touched)"),
            "{msg}"
        );
        assert_eq!(t.snapshot(), before, "{v:?}: a refusal wrote");
        assert_eq!(
            fs::read_to_string(bin.join("crucible")).unwrap(),
            stub("new-build")
        );

        // A non-executable .prev is refused too.
        let t = Tree::new("noexec", v);
        let bin = rollback_fixture(&t, ["old", "old"]);
        fs::set_permissions(
            bin.join("cde-login.prev"),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        let before = t.snapshot();
        let out = t.run(&["--rollback"]);
        assert_eq!(out.status.code(), Some(1), "{v:?}: {}", text(&out));
        assert!(text(&out).contains("is not executable"), "{}", text(&out));
        assert_eq!(t.snapshot(), before);
    });
}

#[test]
fn upgrade_keeps_an_atomic_executable_prev_and_no_temp_files() {
    each_variant(|v| {
        let t = Tree::new("upgrade", v);
        let bin = t.dest().join("opt/cde/bin");
        fs::create_dir_all(&bin).unwrap();
        write_exec(
            &bin.join("crucible"),
            "#!/bin/sh\n# previous crucible\necho old\n",
        );
        let out = t.run(&[]);
        assert_eq!(out.status.code(), Some(0), "{v:?}: {}", text(&out));
        let prev = bin.join("crucible.prev");
        assert_eq!(
            fs::read_to_string(&prev).unwrap(),
            "#!/bin/sh\n# previous crucible\necho old\n"
        );
        assert_eq!(mode(&prev), 0o755);
        assert_eq!(
            fs::read(bin.join("crucible")).unwrap(),
            fs::read(t.scripts.join("crucible")).unwrap()
        );
        let temps: Vec<_> = fs::read_dir(&bin)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(".greeter-install."))
            .collect();
        assert!(temps.is_empty(), "{v:?}: temp files left: {temps:?}");
    });
}
