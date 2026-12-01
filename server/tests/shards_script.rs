//! `deploy/kubernetes/shards.sh`, which keeps each database's name in a
//! cluster leading to the shard that has it, run against real servers.
//!
//! There is no cluster here. A stand-in for `kubectl` answers the five
//! things the script asks of it: how many shards there are, a command
//! run beside one of them (the real `database` binary, against a real
//! server), and a name made, listed and removed, which it keeps as
//! files. So what is proved is the script's own part: where it puts a
//! database, what it does to move one, and that the names follow what
//! the shards hold, also after something was cut short. That a cluster
//! does with those names what the stand-in does is not proved here.
//! R-O16.
#![cfg(unix)]

mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};

use common::*;

const KUBECTL: &str = r#"#!/bin/sh
# kubectl, as far as shards.sh uses it.
[ "$1" = "-n" ] && { [ "$2" = "shards" ] || exit 9; shift 2; }
verb=$1
shift
case $verb in
get)
    case $1 in
    statefulset)
        set -- $FAKE_PORTS
        printf '%s' $#
        ;;
    service)
        for name in "$FAKE_NAMES"/*; do
            [ -e "$name" ] || continue
            echo "$(basename "$name") $(cat "$name")"
        done
        ;;
    *) exit 9 ;;
    esac
    ;;
apply)
    manifest=$(cat)
    name=$(printf '%s\n' "$manifest" | sed -n 's/^  name: //p')
    printf '%s\n' "$manifest" | grep -q '^  type: ExternalName$' || exit 9
    printf '%s\n' "$manifest" | sed -n 's/^  externalName: //p' > "$FAKE_NAMES/$name"
    ;;
delete)
    [ "$1" = "service" ] || exit 9
    name=$2
    [ -e "$FAKE_NAMES/$name" ] || [ "${3:-}" = "--ignore-not-found" ] || { echo "not found" >&2; exit 1; }
    rm -f "${FAKE_NAMES:?}/${name:?}"
    ;;
exec)
    [ "$1" = "-i" ] && shift
    pod=$1
    [ "$2 $3 $4" = "-c database --" ] || exit 9
    shift 4
    shard=${pod##*-}
    case " $FAKE_DOWN " in
    *" $shard "*) echo "error: pod $pod is not running" >&2; exit 1 ;;
    esac
    port_of() { set -- $1 $FAKE_PORTS; shift "$1"; echo "$2"; }
    # Another shard, named as one pod names another: its address here.
    n=$#
    while [ "$n" -gt 0 ]; do
        arg=$1
        shift
        case $arg in
        database-*.database) other=${arg#database-}; arg=127.0.0.1:$(port_of "${other%.database}") ;;
        esac
        set -- "$@" "$arg"
        n=$((n - 1))
    done
    DATABASE_LISTEN=127.0.0.1:$(port_of "$shard") exec "$@"
    ;;
*) exit 9 ;;
esac
"#;

struct Cluster {
    shards: Vec<TestServer>,
    dir: TempDir,
}

impl Cluster {
    async fn of(shards: usize) -> Cluster {
        let dir = TempDir::new();
        std::fs::create_dir(dir.path().join("names")).unwrap();
        std::fs::create_dir(dir.path().join("bin")).unwrap();
        let kubectl = dir.path().join("bin/kubectl");
        std::fs::write(&kubectl, KUBECTL).unwrap();
        std::fs::set_permissions(&kubectl, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_database"), dir.path().join("bin/database")).unwrap();
        let mut servers = Vec::new();
        for _ in 0..shards {
            servers.push(TestServer::start().await);
        }
        Cluster { shards: servers, dir }
    }

    /// Runs the script. `down` are the shards whose pods are not there.
    fn run_with(&self, args: &[&str], down: &str) -> (bool, String) {
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../deploy/kubernetes/shards.sh");
        let ports: Vec<String> = self.shards.iter().map(|shard| shard.port.to_string()).collect();
        let out = Command::new("sh")
            .arg(script)
            .args(["-n", "shards"])
            .args(args)
            .env("PATH", format!("{}:{}", self.dir.path().join("bin").display(), std::env::var("PATH").unwrap_or_default()))
            .env("FAKE_PORTS", ports.join(" "))
            .env("FAKE_NAMES", self.dir.path().join("names"))
            .env("FAKE_DOWN", down)
            .env("DATABASE_ADMIN_PASSWORD", ADMIN_PASSWORD)
            .env("DATABASE_PASSWORD", PASSWORD)
            .env_remove("KUBECTL")
            .env_remove("DATABASE_NAMESPACE")
            .env_remove("DATABASE_STATEFULSET")
            .env_remove("CLUSTER_DOMAIN")
            .env_remove("DATABASE_HOST")
            .env_remove("DATABASE_SOCKET")
            .env_remove("DATABASE_TLS_CERT")
            .env_remove("DATABASE_TO_ADMIN_PASSWORD")
            .stdin(Stdio::null())
            .output()
            .expect("the script runs");
        (out.status.success(), format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
    }

    fn run(&self, args: &[&str]) -> String {
        let (ok, said) = self.run_with(args, "");
        assert!(ok, "shards.sh {args:?} failed: {said}");
        said
    }

    fn fails(&self, args: &[&str]) -> String {
        let (ok, said) = self.run_with(args, "");
        assert!(!ok, "shards.sh {args:?} went through: {said}");
        said
    }

    /// The shard a database's name leads to, if it has a name.
    fn leads_to(&self, database: &str) -> Option<usize> {
        let target = std::fs::read_to_string(self.dir.path().join("names").join(format!("db-{database}"))).ok()?;
        let target = target.trim();
        let shard = target.strip_prefix("database-")?.strip_suffix(".database.shards.svc.cluster.local").unwrap_or_else(|| panic!("{target} is not a shard's name in the cluster"));
        Some(shard.parse().unwrap())
    }

    /// A client that went by the database's name.
    async fn client(&self, database: &str) -> DbResult<Client> {
        let shard = self.leads_to(database).unwrap_or_else(|| panic!("{database} has no name"));
        Client::connect_url(&self.shards[shard].url(database)).await
    }

    async fn held(&self, shard: usize) -> Vec<String> {
        let mut names = self.shards[shard].admin().await.admin().list_databases().await.unwrap();
        names.sort();
        names
    }
}

fn notes() -> TableDef {
    TableDef::new("notes").column(ColumnDef::new("id", Type::Int)).primary_key(["id"])
}

#[tokio::test(flavor = "multi_thread")]
async fn databases_are_spread_over_the_shards_and_reached_by_name() -> DbResult<()> {
    let cluster = Cluster::of(3).await;
    // Each goes to the shard with the fewest, the lowest first.
    let said = cluster.run(&["create", "shop"]);
    assert!(said.contains("created on shard 0") && said.contains("database://shop:<password>@db-shop.shards.svc.cluster.local:5454"), "{said}");
    cluster.run(&["create", "blog"]);
    cluster.run(&["create", "wiki"]);
    cluster.run(&["create", "mail"]);
    cluster.run(&["create", "ledger", "--on", "2"]);
    assert_eq!(cluster.held(0).await, ["mail", "shop"]);
    assert_eq!(cluster.held(1).await, ["blog"]);
    assert_eq!(cluster.held(2).await, ["ledger", "wiki"]);
    cluster.run(&["create", "forum"]);
    assert_eq!(cluster.held(1).await, ["blog", "forum"]);
    for (database, shard) in [("shop", 0), ("blog", 1), ("wiki", 2), ("mail", 0), ("ledger", 2), ("forum", 1)] {
        assert_eq!(cluster.leads_to(database), Some(shard), "{database}");
        // With the password it was created with, by its name.
        let db = cluster.client(database).await?;
        db.create_table(notes()).await?;
        db.insert(Insert::into("notes").set("id", shard as i64)).await?;
    }
    let listed = cluster.run(&["list"]);
    assert!(listed.contains("shop\tshard 0\tdatabase://shop:<password>@db-shop.shards.svc.cluster.local:5454"), "{listed}");
    assert_eq!(listed.lines().count(), 6, "{listed}");

    // What cannot be done is refused before anything is.
    assert!(cluster.fails(&["create", "shop"]).contains("already exists, on shard 0"));
    assert!(cluster.fails(&["create", "my_shop"]).contains("cannot be a name in the cluster"));
    assert!(cluster.fails(&["create", "more", "--on", "3"]).contains("no shard 3"));
    assert!(cluster.fails(&["move", "shop", "7"]).contains("no shard 7"));
    assert!(cluster.fails(&["move", "shop", "0"]).contains("already"));
    assert!(cluster.fails(&["move", "nothing", "1"]).contains("no shard that answered has"));
    assert!(cluster.fails(&["drop", "nothing"]).contains("no shard that answered has"));
    assert_eq!(cluster.held(0).await, ["mail", "shop"]);
    assert!(cluster.leads_to("my_shop").is_none() && cluster.leads_to("more").is_none());
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_database_is_moved_and_its_name_follows() -> DbResult<()> {
    let cluster = Cluster::of(3).await;
    cluster.run(&["create", "shop"]);
    let before = cluster.client("shop").await?;
    before.create_table(notes()).await?;
    before.insert(Insert::into("notes").set("id", 1)).await?;

    let said = cluster.run(&["move", "shop", "2"]);
    assert!(said.contains("moved from shard 0 to shard 2"), "{said}");
    assert!(cluster.held(0).await.is_empty());
    assert_eq!(cluster.held(2).await, ["shop"]);
    assert_eq!(cluster.leads_to("shop"), Some(2));
    assert_eq!(before.query(Query::table("notes")).await.unwrap_err().code, ErrorCode::Unavailable);
    let after = cluster.client("shop").await?;
    assert_eq!(column::<i64>(&after.query(Query::table("notes")).await?, "id"), [1]);
    after.insert(Insert::into("notes").set("id", 2)).await?;

    // A shard is emptied before it is taken away: what the last one
    // holds goes to the others.
    cluster.run(&["create", "wiki", "--on", "2"]);
    for (database, to) in [("shop", "0"), ("wiki", "1")] {
        cluster.run(&["move", database, to]);
    }
    assert!(cluster.held(2).await.is_empty());
    assert_eq!(column::<i64>(&cluster.client("shop").await?.query(Query::table("notes")).await?, "id"), [1, 2]);

    cluster.run(&["drop", "wiki"]);
    assert!(cluster.held(1).await.is_empty() && cluster.leads_to("wiki").is_none());
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn the_names_are_made_again_from_what_the_shards_hold() -> DbResult<()> {
    let cluster = Cluster::of(3).await;
    cluster.run(&["create", "shop"]);
    cluster.run(&["create", "blog"]);
    assert!(cluster.run(&["sync"]).is_empty(), "nothing to put right");

    // Done beside the script: a database made on a shard, one dropped
    // there, and one moved by the command alone, as the script does it
    // before it is cut off.
    cluster.shards[2].admin().await.admin().create_database("wiki", PASSWORD).await?;
    cluster.shards[2].admin().await.admin().create_database("under_score", PASSWORD).await?;
    cluster.shards[1].admin().await.admin().drop_database("blog").await?;
    move_database(&cluster.shards[0].admin().await, &cluster.shards[1].admin().await, "shop").await?;
    assert_eq!(cluster.leads_to("shop"), Some(0), "the name still leads where the database was");
    let listed = cluster.run(&["list"]);
    assert!(listed.contains("shop\tshard 1\tits name leads to shard 0") && listed.contains("wiki\tshard 2\thas no name") && listed.contains("blog\ton no shard that answered"), "{listed}");

    let said = cluster.run(&["sync"]);
    assert!(said.contains("shop: its name now leads to shard 1, from 0") && said.contains("wiki: its name now leads to shard 2") && said.contains("blog: no shard has it"), "{said}");
    assert!(said.contains("under_score, on shard 2, cannot be a name in the cluster") && said.contains("reach it at database-2.database.shards.svc.cluster.local"), "{said}");
    assert_eq!((cluster.leads_to("shop"), cluster.leads_to("wiki"), cluster.leads_to("blog"), cluster.leads_to("under_score")), (Some(1), Some(2), None, None));
    cluster.client("shop").await?.ping().await?;
    cluster.client("wiki").await?.ping().await?;
    assert!(cluster.run(&["sync"]).contains("under_score"), "said again, and nothing else to do");

    // A shard that does not answer: what it holds is not known, so no
    // name is taken away for it and none is given out.
    let (ok, said) = cluster.run_with(&["sync"], "1");
    assert!(!ok && said.contains("shard 1 (database-1) does not answer") && said.contains("shop is on no shard that answered, and its name is left leading to shard 1"), "{said}");
    assert_eq!(cluster.leads_to("shop"), Some(1));
    let (ok, said) = cluster.run_with(&["create", "more"], "1");
    assert!(!ok && said.contains("every shard must answer"), "{said}");
    assert!(cluster.held(0).await.is_empty() && cluster.leads_to("more").is_none());
    // The shards that do answer are still looked after.
    cluster.shards[0].admin().await.admin().create_database("late", PASSWORD).await?;
    let (ok, said) = cluster.run_with(&["sync"], "1");
    assert!(!ok && said.contains("late: its name now leads to shard 0"), "{said}");
    let (ok, said) = cluster.run_with(&["move", "late", "1"], "1");
    assert!(!ok && said.contains("was not moved"), "{said}");
    assert_eq!(cluster.held(0).await, ["late"]);

    // A database on two shards, which only a move cut off at its last
    // step leaves: nothing is chosen for the operator, and the name
    // stays with the one clients were writing to.
    cluster.shards[0].admin().await.admin().create_database("shop", PASSWORD).await?;
    let said = cluster.fails(&["sync"]);
    assert!(said.contains("shop is on shards 0 1 at once, and its name leads to shard 1"), "{said}");
    assert_eq!(cluster.leads_to("shop"), Some(1));
    assert!(cluster.fails(&["move", "shop", "2"]).contains("several shards"));
    assert!(cluster.fails(&["drop", "shop"]).contains("several shards"));
    assert!(cluster.run(&["list"]).contains("shop\tshard 0 1\ton several shards"));
    cluster.shards[0].admin().await.admin().drop_database("shop").await?;
    cluster.run(&["sync"]);
    assert_eq!(cluster.leads_to("shop"), Some(1));
    Ok(())
}
