//! `wisker bench`: measure the hot paths on this machine with synthetic data.

use anyhow::Result;
use std::time::{Duration, Instant};

use wisker_core::context::ProjectInfo;
use wisker_exec::{ExecSpec, Io};
use wisker_predict::{Model, Query, Rules, persist};
use wisker_store::{Event, Origin, Recorder, SessionMode, Store};

use crate::app::App;
use crate::style::{bold, cyan, gray};

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// A plausible developer history: recurring workflows with variation, across projects.
fn synthetic(n: usize) -> Vec<(String, String, i32)> {
    let flows: &[&[&str]] = &[
        &["git status", "git add -A", "git commit -m \"wip {i}\"", "git push"],
        &["cargo build", "cargo test", "cargo clippy --all-targets"],
        &["npm install", "npm run build", "npm test", "npm run dev"],
        &["docker compose up -d", "docker ps", "docker logs -f api{k}"],
        &["kubectl get pods -n team{k}", "kubectl describe pod web-{i} -n team{k}", "kubectl logs web-{i} -n team{k}"],
        &["python -m venv .venv", "pip install -r requirements.txt", "pytest -q", "python manage.py runserver"],
        &["ls", "cd src", "vim main{k}.rs", "cd .."],
        &["git fetch", "git checkout -b feature/{k}", "git rebase origin/main"],
    ];
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut out = Vec::with_capacity(n);
    while out.len() < n {
        let flow = flows[rng.below(flows.len())];
        let dir = format!("/home/dev/project{}", rng.below(40));
        for step in flow.iter() {
            let cmd = step.replace("{i}", &rng.below(5000).to_string()).replace("{k}", &rng.below(12).to_string());
            let exit = if rng.below(12) == 0 { 1 } else { 0 };
            out.push((cmd, dir.clone(), exit));
            if out.len() >= n {
                break;
            }
        }
    }
    out
}

fn percentiles(mut v: Vec<Duration>) -> (Duration, Duration, Duration, Duration) {
    v.sort_unstable();
    let at = |p: f64| v[((v.len() as f64 - 1.0) * p).round() as usize];
    (at(0.5), at(0.9), at(0.99), *v.last().unwrap_or(&Duration::ZERO))
}

fn us(d: Duration) -> String {
    let u = d.as_secs_f64() * 1e6;
    if u < 1000.0 { format!("{u:.1}µs") } else { format!("{:.2}ms", u / 1000.0) }
}

fn row(group: &str, what: &str, value: String) {
    println!("{} {:<18} {}", cyan(format!("{group:<10}")), what, value);
}

pub fn run(app: &mut App, n: usize) -> Result<i32> {
    let n = n.max(100);
    println!("{}", bold(format!("wisker bench ({n} synthetic history entries)")));

    // ---- prediction ------------------------------------------------------------------
    let data = synthetic(n);
    let mut model = Model::new(14.0);
    let t0 = 1_700_000_000_000u64;
    let start = Instant::now();
    for (i, (cmd, dir, exit)) in data.iter().enumerate() {
        model.observe(cmd, Some(dir), Some(*exit), t0 + i as u64 * 30_000);
    }
    let took = start.elapsed();
    let stats = model.stats();
    row("predict", "learn", format!("{:.2} M observations/s ({} distinct commands)", n as f64 / took.as_secs_f64() / 1e6, stats.commands));

    let rules = Rules::builtin();
    let project = ProjectInfo::default();
    let mut rng = Rng(42);
    let mut lat = Vec::with_capacity(4000);
    let now = t0 + n as u64 * 30_000;
    for _ in 0..4000 {
        let (cmd, dir, _) = &data[rng.below(data.len())];
        let mut cut = rng.below(cmd.len().min(12) + 1);
        while !cmd.is_char_boundary(cut) {
            cut -= 1;
        }
        let prefix = &cmd[..cut];
        let q = Query {
            buffer: prefix,
            cwd: Some(dir),
            last_cmd: None,
            last_exit: None,
            last_output: None,
            project: Some(&project),
            now,
            limit: 6,
        };
        let s = Instant::now();
        let out = model.predict(&q, &rules);
        lat.push(s.elapsed());
        std::hint::black_box(out);
    }
    let (p50, p90, p99, max) = percentiles(lat);
    row("", "suggest (keystroke)", format!("p50 {}  p90 {}  p99 {}  max {}", us(p50), us(p90), us(p99), us(max)));

    let s = Instant::now();
    let bytes = persist::encode(&model, 0);
    let enc = s.elapsed();
    let s = Instant::now();
    let _ = persist::decode(&bytes, 14.0)?;
    let dec = s.elapsed();
    row("", "snapshot", format!("{:.0} KiB, encode {}, load {}", bytes.len() as f64 / 1024.0, us(enc), us(dec)));

    // ---- store -----------------------------------------------------------------------
    let dir = app.paths.tmp_dir().join(format!("bench-{}", wisker_core::ids::random_u64()));
    std::fs::create_dir_all(&dir)?;
    let result = (|| -> Result<()> {
        let mut store = Store::open(&dir)?;
        let start_ev = Event::SessionStart {
            mode: SessionMode::Agent,
            goal: "bench".into(),
            cwd: "/".into(),
            os: std::env::consts::OS.into(),
            shell: "sh".into(),
            backend: None,
            model: None,
            effort: None,
            verify: None,
            recipe: None,
            env: None,
            forked_from: None,
        };
        let mut rec = Recorder::begin(&mut store, &start_ev, "bench")?;
        let events = (n / 10).clamp(200, 5000);
        let mut rng = Rng(7);
        let s = Instant::now();
        for i in 0..events {
            let output = format!("line {i}\n").repeat(16 + rng.below(64));
            let blob = store.put_blob(output.as_bytes())?;
            let ev = Event::Command {
                command: format!("cargo test -p crate{}", i % 17),
                cwd: "/w".into(),
                origin: Origin::Agent,
                exit_code: Some((i % 5 == 0) as i32),
                duration_ms: 1200,
                output: Some(blob),
                output_bytes: output.len() as u64,
                timed_out: false,
                interrupted: false,
                step: None,
            };
            rec.record(&mut store, &ev, "bench")?;
        }
        store.sync()?;
        let took = s.elapsed();
        row(
            "store",
            "record",
            format!("{:.0} events/s (event + output blob + commit + ref CAS, fsync at end)", events as f64 / took.as_secs_f64()),
        );
        let tip = rec.tip.expect("recorded");
        let s = Instant::now();
        let chain = store.session_chain(tip)?;
        row("", "load workflow", format!("{} steps in {}", chain.len(), us(s.elapsed())));
        let s = Instant::now();
        let r = store.verify()?;
        let took = s.elapsed();
        row(
            "",
            "verify",
            format!(
                "{} objects, {:.1} MiB in {} ({:.0} MiB/s)",
                r.objects,
                r.bytes as f64 / 1048576.0,
                us(took),
                r.bytes as f64 / 1048576.0 / took.as_secs_f64()
            ),
        );
        Ok(())
    })();
    let _ = std::fs::remove_dir_all(&dir);
    result?;

    // ---- execution -------------------------------------------------------------------
    if wisker_core::shell::resolve_program("git").is_some() {
        let cwd = std::env::current_dir()?;
        let shell = app.shell.clone();
        let mut direct = Vec::new();
        for _ in 0..8 {
            let mut spec = ExecSpec::new("git --version", &cwd, &shell);
            spec.io = Io::Quiet;
            let r = wisker_exec::run(&spec);
            direct.push(r.duration);
        }
        let mut via_shell = Vec::new();
        for _ in 0..4 {
            let s = Instant::now();
            let _ = shell.command("git --version").stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status();
            via_shell.push(s.elapsed());
        }
        let (d50, ..) = percentiles(direct);
        let (s50, ..) = percentiles(via_shell);
        row("exec", "direct spawn", format!("p50 {} (git --version)", us(d50)));
        row(
            "",
            &format!("via {}", shell.name()),
            format!(
                "p50 {} ({:.0}x slower: why wisker skips the shell when it can)",
                us(s50),
                s50.as_secs_f64() / d50.as_secs_f64().max(1e-9)
            ),
        );
    } else {
        row("exec", "skipped", gray("git not found"));
    }
    Ok(0)
}
