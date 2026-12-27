//! 发版脚本 `deploy/app/equip-deploy` 断在半路（断电、Ctrl-C）之后还接得上、退得回的用例。
//!
//! 不装任何东西：脚本里的几个系统目录换成临时目录，`systemctl`、`runuser` 等换成假的，点检程序也换成一个小脚本，
//! 只记「库现在是第几版表结构、服务在不在跑、有哪些备份」这几件与发版有关的事。真机上整套装一遍在 CI 的裸机部署作业里。
//! 「断电」用假程序在某一步直接杀掉发版脚本来模拟，脚本没有机会收尾。
#![cfg(target_os = "linux")]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// 假的点检程序：`@SCHEMA@` 换成这一版的表结构版本号。库就是一个写着版本号的文件；备份编号里带着备份时的版本号。
const PROGRAM: &str = r#"#!/bin/sh
schema=@SCHEMA@
db="$WORLD/db"
cut_power() { [ "$(cat "$WORLD/cut-at" 2>/dev/null)" != "$1" ] || { rm "$WORLD/cut-at"; kill -9 "$PPID"; exit 1; }; }
case "$*" in
    "schema-version main") echo "$schema" ;;
    "main pg check") [ "$(cat "$db")" = "$schema" ] ;;
    "main pg migrate") echo "$schema" > "$db"; cut_power migrated ;;
    "main backup run")
        count=$(($(cat "$WORLD/backups" 2>/dev/null || echo 0) + 1)); echo "$count" > "$WORLD/backups"
        echo "备份 第$(cat "$db")版的库-$count 完成：数据库 1 张表" ;;
    "main backup restore "*)
        saved=${4#第}; saved=${saved%%版*}
        [ "$saved" -le "$schema" ] || { echo "备份来自更新的程序" >&2; exit 1; }
        echo "$saved" > "$db" ;;
    healthcheck*) [ -f "$WORLD/running" ] ;;
    *) echo "假程序不认识：$*" >&2; exit 2 ;;
esac
"#;

/// 假的 systemctl：服务要起得来，现行版得认得库。
const SYSTEMCTL: &str = r#"#!/bin/sh
case "$1" in
    start|restart)
        [ "$(cat "$WORLD/cut-at" 2>/dev/null)" != start ] || { rm "$WORLD/cut-at"; kill -9 "$PPID"; exit 1; }
        "$WORLD/opt/main/current/equip-inspection" main pg check && touch "$WORLD/running" ;;
    stop)
        rm -f "$WORLD/running"
        [ "$(cat "$WORLD/cut-at" 2>/dev/null)" != stopped ] || { rm "$WORLD/cut-at"; kill -9 "$PPID"; exit 1; } ;;
    is-active) [ -f "$WORLD/running" ] ;;
esac
"#;

struct World {
    dir: tempfile::TempDir,
}

fn executable(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

impl World {
    fn new() -> World {
        let world = World { dir: tempfile::tempdir().unwrap() };
        for name in ["bin", "etc", "opt/main/releases", "backup"] {
            std::fs::create_dir_all(world.path(name)).unwrap();
        }
        let root = world.dir.path().display().to_string();
        let mut script = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../deploy/app/equip-deploy")).unwrap();
        for (real, fake) in [
            ("OPT=/opt/equip-inspection\n", format!("OPT={root}/opt\n")),
            ("ETC=/etc/equip-inspection\n", format!("ETC={root}/etc\n")),
            ("exec 9> /run/lock/equip-deploy.lock\n", format!("exec 9> {root}/lock\n")),
            ("    sleep 5\n", String::new()), // 真机上多看几秒服务有没有崩，这里不用等
        ] {
            assert!(script.contains(real), "脚本里没有「{}」，这个用例要跟着改", real.trim());
            script = script.replacen(real, &fake, 1);
        }
        executable(&world.path("equip-deploy"), &script);
        executable(&world.path("bin/systemctl"), SYSTEMCTL);
        executable(&world.path("bin/id"), "#!/bin/sh\necho 0\n");
        executable(&world.path("bin/journalctl"), "#!/bin/sh\n");
        // runuser -u 账号 -- 程序 参数…：直接跑程序；install 去掉换属主的参数（测试不是 root）
        executable(&world.path("bin/runuser"), "#!/bin/sh\nshift 3\nexec \"$@\"\n");
        executable(&world.path("bin/install"), "#!/bin/bash\nargs=()\nwhile [ $# -gt 0 ]; do case \"$1\" in -o|-g) shift 2 ;; *) args+=(\"$1\"); shift ;; esac; done\nexec /usr/bin/install \"${args[@]}\"\n");
        std::fs::write(world.path("etc/main.env"), format!("MAIN_BACKUP_DIR={root}/backup\n")).unwrap();
        std::fs::write(world.path("etc/main-backup.env"), "MAIN_PG_MIGRATE_URL=x\n").unwrap();
        world.write("db", "1");
        world
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }
    fn write(&self, name: &str, text: &str) {
        std::fs::write(self.path(name), text).unwrap();
    }
    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.path(name)).unwrap_or_default().trim().to_string()
    }

    /// 跑一条 equip-deploy 命令，返回（成功没有, 全部输出）。
    fn deploy(&self, args: &[&str]) -> (bool, String) {
        let path = format!("{}:{}", self.path("bin").display(), std::env::var("PATH").unwrap());
        let output = Command::new("sh").arg(self.path("equip-deploy")).args(args).env("PATH", path).env("WORLD", self.dir.path()).output().unwrap();
        (output.status.success(), String::from_utf8_lossy(&output.stdout).to_string() + &String::from_utf8_lossy(&output.stderr))
    }

    /// 发一版表结构为 `schema` 的程序。
    fn release(&self, version: &str, schema: u32) -> (bool, String) {
        let program = self.path(&format!("program-{version}"));
        executable(&program, &PROGRAM.replace("@SCHEMA@", &schema.to_string()));
        self.deploy(&["release", "main", program.to_str().unwrap(), version])
    }

    /// 同上，但在某一步断电：stopped 停完服务、migrated 建完表、start 换好程序正要起服务。
    fn release_with_power_cut(&self, version: &str, schema: u32, at: &str) {
        self.write("cut-at", at);
        let (ok, log) = self.release(version, schema);
        assert!(!ok && !self.path("cut-at").exists(), "应在「{at}」断掉：{log}");
        assert!(!self.path("running").exists(), "断在服务停着的时候");
    }

    /// 现行版、库的表结构版本、服务在不在跑。
    fn state(&self) -> (String, String, bool) {
        let current = std::fs::read_link(self.path("opt/main/current")).unwrap();
        (current.file_name().unwrap().to_string_lossy().to_string(), self.read("db"), self.path("running").exists())
    }
}

fn state(version: &str, schema: &str, running: bool) -> (String, String, bool) {
    (version.into(), schema.into(), running)
}

/// 断在建完表之后：重跑时库已经是新版的样子，再备份就只剩新版的备份、退不回旧版了。必须接着用头一次备的那份。
#[test]
fn 建完表断电_重跑接着做_回退仍用升级前那份备份() {
    let world = World::new();
    assert!(world.release("1.0", 1).0);
    world.release_with_power_cut("2.0", 2, "migrated");
    assert!(world.deploy(&["status", "main"]).1.contains("上次升级到 2.0 没做完"));

    let (ok, log) = world.release("2.0", 2);
    assert!(ok && log.contains("升级前备份仍用当时那份：第1版的库-1"), "{log}");
    assert_eq!((world.state(), world.read("backups").as_str()), (state("2.0", "2", true), "1"), "没有再备一份");
    assert!(!world.deploy(&["status", "main"]).1.contains("没做完"));

    let (ok, log) = world.deploy(&["rollback", "main"]);
    assert!(!ok && log.contains("第1版的库-1") && log.contains("--with-data"), "{log}");
    let (ok, log) = world.deploy(&["rollback", "main", "--with-data"]);
    assert!(ok, "{log}");
    assert_eq!(world.state(), state("1.0", "1", true));
}

/// 断在建完表之后不想升了：「退回」是退到升级前那一版，不是再往前退一版。
#[test]
fn 建完表断电_不升了_退回升级前那一版() {
    let world = World::new();
    assert!(world.release("1.0", 1).0);
    assert!(world.release("1.1", 1).0);
    world.release_with_power_cut("2.0", 2, "migrated");
    let (ok, log) = world.deploy(&["rollback", "main"]);
    assert!(!ok && log.contains("2.0 改过表结构，旧版 1.1 不认得"), "{log}");
    let (ok, log) = world.deploy(&["rollback", "main", "--with-data"]);
    assert!(ok, "{log}");
    assert_eq!(world.state(), state("1.1", "1", true));
    assert!(!world.deploy(&["status", "main"]).1.contains("没做完"));
}

/// 断在停服务之后、库还没动：重跑要重新备份——旧版可能又跑了几天，拿几天前的备份当「升级前」会丢这几天的数据；不升了就直接起回来。
#[test]
fn 停完服务断电_库没动_重跑重新备份_退回直接起来() {
    let world = World::new();
    assert!(world.release("1.0", 1).0);
    assert!(world.release("1.1", 1).0);
    world.release_with_power_cut("2.0", 2, "stopped");
    let (ok, log) = world.deploy(&["rollback", "main"]);
    assert!(ok, "{log}");
    assert_eq!(world.state(), state("1.1", "1", true));

    world.release_with_power_cut("2.0", 2, "stopped");
    let backups = world.read("backups").parse::<u32>().unwrap();
    let (ok, log) = world.release("2.0", 2);
    assert!(ok && log.contains(&format!("升级前备份：第1版的库-{}", backups + 1)), "{log}");
    assert_eq!(world.state(), state("2.0", "2", true));
}

/// 断在换好程序、正要起服务的时候：重跑同一条命令接着起，不说「现在跑的就是这一版」把人挡回去；真在跑着才挡。
#[test]
fn 起服务前断电_重跑同一条接着起() {
    let world = World::new();
    assert!(world.release("1.0", 1).0);
    world.release_with_power_cut("2.0", 2, "start");
    assert_eq!(world.state(), state("2.0", "2", false));
    let (ok, log) = world.release("2.0", 2);
    assert!(ok && log.contains("接着起服务"), "{log}");
    assert_eq!(world.state(), state("2.0", "2", true));
    let (ok, log) = world.release("2.0", 2);
    assert!(!ok && log.contains("现在跑的就是 2.0"), "{log}");
    let (ok, log) = world.deploy(&["rollback", "main", "--with-data"]);
    assert!(ok, "{log}");
    assert_eq!(world.state(), state("1.0", "1", true));
}
