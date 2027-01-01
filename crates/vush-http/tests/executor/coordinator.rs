//! The run coordinator on the real executors: the file and scenario stores and
//! pools, two scenarios side by side.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

use rustls::RootCertStore;
use vush_config::Format;
use vush_core::runner::{
    ClosedEnd, Coordinator, HookEnd, HookRun, IterationEnd, LoadEnd, RunEnd, RunSinks, ScenarioEnd,
    StepReport, UserSinks, Variables, Vu,
};
use vush_http::{Executors, Tokio};

use crate::common::{NO_DIR, Seen, spawn_peer_log};

/// Sinks that drop every report and ending.
struct Ignored;

impl UserSinks for Ignored {
    type Steps = fn(StepReport);
    type Ends = fn(Vu, IterationEnd);

    fn sinks(&self, _: NonZeroU32) -> (Self::Steps, Self::Ends) {
        (|_| {}, |_, _| {})
    }
}

impl RunSinks for Ignored {
    type Hooks = fn(StepReport);
    type Users = Ignored;

    fn hook(&self, _: HookRun) -> Self::Hooks {
        |_| {}
    }

    fn users(&self, _: usize) -> Arc<Self::Users> {
        Arc::new(Ignored)
    }
}

/// A file whose `setup` stores a token, with two scenarios of three users who
/// each run two iterations, each scenario storing a tag of its own.
fn coordinated(addr: SocketAddr) -> String {
    let scenarios: String = ["a", "b"]
        .iter()
        .map(|name| {
            format!(
                r#"
  - name: {name}
    load: {{ model: closed_vus, vus: 3, iterations: 2 }}
    setup:
      - request: {{ method: GET, url: "http://{addr}/login?vu={name}", extract: {{ tag: {{ json_path: "$.token" }} }} }}
    teardown:
      - request: {{ method: GET, url: "http://{addr}/bye?vu=${{scenario.tag}}" }}
    steps:
      - request: {{ method: GET, url: "http://{addr}/p?vu=${{global.token}}.${{scenario.tag}}.${{vu.id}}" }}"#
            )
        })
        .collect();
    format!(
        r#"
schema_version: 1
name: coordinated
http: {{ timeout: 5s, pool: scenario }}
setup:
  - request: {{ method: GET, url: "http://{addr}/set", extract: {{ token: {{ json_path: "$.token" }} }} }}
teardown:
  - request: {{ method: GET, url: "http://{addr}/end?vu=${{global.token}}" }}
scenarios:{scenarios}
"#
    )
}

/// The connections of the requests `of` picks.
fn peers(seen: &[Seen], of: impl Fn(&Seen) -> bool) -> HashSet<SocketAddr> {
    seen.iter().filter(|r| of(r)).map(|r| r.peer).collect()
}

/// Each scenario's users send the file's token and their own scenario's tag,
/// between that scenario's `setup` and `teardown`, and the file level and
/// each scenario keep their connections to themselves.
#[tokio::test(flavor = "multi_thread")]
async fn two_scenarios_keep_their_stores_and_pools_apart() {
    let server = spawn_peer_log().await;
    let yaml = coordinated(server.addr);
    let plan = Arc::new(vush_config::parse(&yaml, Format::Yaml).expect("the plan is valid"));
    let executors = Executors::with_roots(&plan, NO_DIR.as_ref(), RootCertStore::empty()).unwrap();
    let scenarios = (0..2)
        .map(|index| executors.shared_scenario(index).unwrap())
        .collect();
    let coordinator = Coordinator::new(
        plan,
        executors.shared_file(),
        scenarios,
        Arc::new(Tokio),
        Arc::new(Variables::new()),
    )
    .unwrap();

    let end = tokio::time::timeout(Duration::from_secs(30), coordinator.run(&Tokio, &Ignored))
        .await
        .expect("the run ends");

    assert!(!end.failed());
    let clean = ScenarioEnd {
        setup: Some(HookEnd::Completed),
        users: Some(LoadEnd::Closed(ClosedEnd {
            unfinished: 0,
            failed_setups: 0,
            failed_teardowns: 0,
        })),
        teardown: Some(HookEnd::Completed),
    };
    assert_eq!(
        end,
        RunEnd {
            file_setup: HookEnd::Completed,
            scenarios: vec![clean.clone(), clean],
            file_teardown: HookEnd::Completed,
        }
    );

    let seen = server.seen();
    let first = seen.first().expect("requests were sent");
    assert_eq!(first.path, "/set");
    let last = seen.last().expect("requests were sent");
    assert_eq!((last.path.as_str(), last.vu.as_str()), ("/end", "t"));

    let mut sent: Vec<&str> = seen
        .iter()
        .filter(|r| r.path == "/p")
        .map(|r| r.vu.as_str())
        .collect();
    sent.sort_unstable();
    let expected: Vec<&str> = [
        "t.t-a.1", "t.t-a.2", "t.t-a.3", "t.t-b.4", "t.t-b.5", "t.t-b.6",
    ]
    .into_iter()
    .flat_map(|value| [value, value])
    .collect();
    assert_eq!(sent, expected);

    let mut connections = vec![peers(&seen, |r| r.path == "/set" || r.path == "/end")];
    for name in ["a", "b"] {
        let tag = format!("t-{name}");
        let prefix = format!("t.{tag}.");
        let login = |r: &Seen| r.path == "/login" && r.vu == name;
        let bye = |r: &Seen| r.path == "/bye" && r.vu == tag;
        let step = |r: &Seen| r.path == "/p" && r.vu.starts_with(&prefix);

        let login_at = seen.iter().position(login).expect("the setup ran");
        let bye_at = seen.iter().position(bye).expect("the teardown ran");
        let first_step = seen.iter().position(step).expect("the users ran");
        let last_step = seen.iter().rposition(step).expect("the users ran");
        assert!(login_at < first_step, "{seen:?}");
        assert!(last_step < bye_at, "{seen:?}");

        connections.push(peers(&seen, |r| login(r) || bye(r) || step(r)));
    }
    for (index, one) in connections.iter().enumerate() {
        for other in &connections[index + 1..] {
            assert!(one.is_disjoint(other), "{seen:?}");
        }
    }
}
