//! Realistic Nix/minihydra deployment demo showcasing the merged `goodlog` UI:
//! - real `follows_from` dependency DAG with shared diamond dependencies (`also for ...`)
//! - queued waiting spans via `pb_start()` (paused clocks until dependencies finish and entered)
//! - `unit = "bytes"` transfers (remaining-first sizes, no bars, anti-double-counted rates)
//! - unitless progress bars without percent numbers (countable `n/m` vs bar-only `>= 100`)
//! - deduplicated span-named logs, ANSI-preserving wrapping, closing tallies
//! - floating rounded-corner prompts with `+1 waiting` queue badge and hidden password input
//!
//! Run with: `cargo run -p goodlog-subscriber --example demo --features progress`

use std::time::{Duration, Instant};

use clap::Parser as _;
use goodlog_progress::SpanExt as _;
use goodlog_prompt::{Answer, Error, Prompt, Question, ask};
use goodlog_subscriber::{LogOpts, setup_logging};
use tokio::time::sleep;
use tracing::{Span, error, info, info_span, warn};

const TICK: Duration = Duration::from_millis(60);
const BUILDERS: usize = 8;
const PHASES: [&str; 5] = [
	"unpackPhase",
	"configurePhase",
	"buildPhase",
	"checkPhase",
	"installPhase",
];

/// `(drv, builder, duration_secs, steps, dependency_indices)`
const BUILDS: &[(&str, &str, f32, u64, &[usize])] = &[
	("zlib-1.3.1", "build-01", 2.4, 120, &[]),
	("xz-5.8.2", "build-02", 2.8, 120, &[]),
	("openssl-3.6.0", "build-02", 6.5, 240, &[0]),
	("rustc-1.95.0", "build-01", 6.8, 280, &[]),
	("zstd-1.5.6", "build-03", 4.6, 160, &[]),
	("curl-8.17.0", "build-02", 4.8, 180, &[2]),
	("libpq-18.1", "build-03", 5.0, 200, &[0, 2]),
	("llvm-21.1.7", "build-03", 7.5, 320, &[1]),
	("systemd-259", "build-02", 6.2, 220, &[1]),
	("linux-7.3.5", "build-01", 8.2, 360, &[1]),
	("remowt-agent-0.4.2", "build-01", 5.2, 200, &[3, 4]),
	("fleet-daemon-0.9.1", "build-02", 4.5, 180, &[2, 5]),
	("postgresql-18.1", "build-03", 4.8, 180, &[6]),
	("nginx-1.29.4", "build-02", 4.0, 150, &[0, 2]),
	("initrd-linux-7.3.5", "build-01", 3.6, 140, &[9, 8]),
	(
		"nixos-system-eu-west-1",
		"localhost",
		3.2,
		120,
		&[10, 11, 12, 13, 14],
	),
];

const DOWNLOAD_PATHS: &[(&str, &str, &str, u64)] = &[
	("glibc-2.42-51", "cache.nixos.org", "build-02", 48_000_000),
	("gcc-15.2.0-lib", "cache.nixos.org", "build-01", 92_000_000),
	("icu4c-76.1", "attic.delta.rocks", "build-03", 44_000_000),
	(
		"python3-3.13.11",
		"cache.nixos.org",
		"build-02",
		112_000_000,
	),
	("perl-5.42.0", "cache.nixos.org", "build-01", 58_000_000),
	(
		"llvm-21.1.7-lib",
		"cache.nixos.org",
		"build-03",
		240_000_000,
	),
	("binutils-2.43.1", "cache.nixos.org", "build-02", 36_000_000),
	("mesa-24.3.1", "cache.nixos.org", "build-01", 64_000_000),
	("firmware-linux", "cache.nixos.org", "build-01", 180_000_000),
	("ncurses-6.6", "cache.nixos.org", "build-03", 18_000_000),
];

const UPLOAD_PATHS: &[(&str, &str, &str, u64)] = &[
	(
		"fleet-closure-eu-west-1",
		"build-01",
		"attic.delta.rocks",
		76_000_000,
	),
	(
		"remowt-closure-eu-west-1",
		"build-02",
		"attic.delta.rocks",
		52_000_000,
	),
];

struct BuildState {
	span: Option<Span>,
	started: Option<Instant>,
	phase: usize,
	ended: bool,
}

struct TransferGroup {
	umbrella: Span,
	active: Vec<(Span, u64, u64, u64)>,
	queued: Vec<usize>,
	moved: u64,
	done: usize,
	total: usize,
	is_upload: bool,
}

impl TransferGroup {
	fn new(
		parent: &Span,
		verb: &'static str,
		from: &str,
		to: &str,
		paths: &[(&str, &str, &str, u64)],
		is_upload: bool,
	) -> Self {
		let total_bytes: u64 = paths.iter().map(|p| p.3).sum();
		let umbrella = if is_upload {
			info_span!(
				target: "minihydra::copy",
				parent: parent,
				"uploading",
				from = from,
				to = to,
				unit = "bytes"
			)
		} else {
			info_span!(
				target: "minihydra::copy",
				parent: parent,
				"copying",
				from = from,
				to = to,
				unit = "bytes"
			)
		};
		umbrella.pb_set_length(total_bytes);
		umbrella.pb_start();
		let _ = verb;
		Self {
			umbrella,
			active: Vec::new(),
			queued: (0..paths.len()).collect(),
			moved: 0,
			done: 0,
			total: paths.len(),
			is_upload,
		}
	}

	fn tick(&mut self, paths: &[(&str, &str, &str, u64)], concurrency: usize) -> bool {
		while self.active.len() < concurrency && !self.queued.is_empty() {
			let idx = self.queued.remove(0);
			let (drv, from, to, size) = paths[idx];
			let span = if self.is_upload {
				info_span!(
					target: "minihydra::copy",
					parent: &self.umbrella,
					"uploading",
					drv = drv,
					from = from,
					to = to,
					unit = "bytes"
				)
			} else {
				info_span!(
					target: "minihydra::copy",
					parent: &self.umbrella,
					"transferring",
					drv = drv,
					from = from,
					to = to,
					unit = "bytes"
				)
			};
			span.pb_set_length(size);
			span.in_scope(|| ());
			let speed = 1_100_000 + ((idx as u64 * 430_000) % 1_900_000);
			self.active.push((span, 0, size, speed));
		}

		for (span, moved, size, step) in &mut self.active {
			let delta = (*step).min(*size - *moved);
			*moved += delta;
			self.moved += delta;
			span.pb_set_position(*moved);
		}
		let before = self.active.len();
		self.active.retain(|(_, moved, size, _)| moved < size);
		self.done += before - self.active.len();
		self.umbrella.pb_set_position(self.moved);
		self.umbrella
			.pb_set_message(&format!("{}/{} paths", self.done, self.total));
		!self.active.is_empty() || !self.queued.is_empty()
	}
}

#[derive(clap::Parser)]
struct Cli {
	#[clap(flatten)]
	log: LogOpts,
	/// Skip interactive prompts (useful for non-interactive or NO_COLOR snapshots).
	#[clap(long)]
	no_prompt: bool,
}

fn spawn_prompt(
	prompt: Prompt,
	question: Question,
) -> tokio::task::JoinHandle<Result<Answer, Error>> {
	tokio::spawn(async move { ask(&prompt, question).await })
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
	let cli = Cli::parse();
	setup_logging(&cli.log)?;

	info!(target: "fleet::deploy", "Using 3 remote builders (build-01, build-02, build-03)");

	let deploy = info_span!(
		target: "fleet::deploy",
		"deploying",
		host = "eu-west-1",
		profile = "prod"
	);
	let _deploy_entered = deploy.enter();

	// Stage 1: Evaluate flake outputs.
	{
		let eval = info_span!(
			target: "minihydra::eval",
			parent: &deploy,
			"evaluating",
			flake = "deltarocks/infra#eu-west-1"
		);
		eval.pb_start();
		eval.in_scope(
			|| info!(target: "minihydra::eval", "Locked 14 flake inputs for x86_64-linux"),
		);
		eval.pb_set_message("instantiating derivations");
		sleep(Duration::from_millis(450)).await;
		eval.in_scope(|| {
			warn!(
				target: "minihydra::eval",
				"'services.postgresql.package' is deprecated; use 'services.postgresql.finalPackage'"
			);
			info!(
				target: "minihydra::schedule",
				builds = BUILDS.len(),
				transfers = DOWNLOAD_PATHS.len() + UPLOAD_PATHS.len(),
				"Planned dependency graph across 3 builders"
			);
		});
		sleep(Duration::from_millis(300)).await;
	}

	// Stage 2: Build closure using real `follows_from` DAG links and `unit = "bytes"` transfers.
	deploy.pb_set_length(BUILDS.len() as u64);
	deploy.pb_set_position(0);

	let mut builds: Vec<BuildState> = BUILDS
		.iter()
		.map(|(drv, on, ..)| BuildState {
			span: Some(info_span!(
				target: "nix::build",
				parent: &deploy,
				"building",
				drv = *drv,
				on = *on
			)),
			started: None,
			phase: 0,
			ended: false,
		})
		.collect();

	// Wire real `follows_from` links (dependents -> dependencies) before starting bars.
	for (build, &(.., needs)) in builds.iter().zip(BUILDS).rev() {
		let span = build.span.as_ref().expect("open");
		for &need in needs {
			span.follows_from(builds[need].span.as_ref().expect("open"));
		}
		span.pb_start();
	}

	let mut downloads = Some(TransferGroup::new(
		&deploy,
		"copying",
		"cache.nixos.org",
		"builders",
		DOWNLOAD_PATHS,
		false,
	));
	let mut uploads = Some(TransferGroup::new(
		&deploy,
		"uploading",
		"builders",
		"attic.delta.rocks",
		UPLOAD_PATHS,
		true,
	));

	let started = Instant::now();
	let mut warned_long = false;
	let mut logged_lto = false;
	let mut logged_fallback = false;
	let mut sign_prompt: Option<tokio::task::JoinHandle<Result<Answer, Error>>> = None;
	let mut pass_prompt: Option<tokio::task::JoinHandle<Result<Answer, Error>>> = None;

	while downloads.is_some() || uploads.is_some() || builds.iter().any(|b| !b.ended) {
		if let Some(ref mut dl) = downloads
			&& !dl.tick(DOWNLOAD_PATHS, 5)
		{
			downloads = None;
		}
		if let Some(ref mut ul) = uploads
			&& !ul.tick(UPLOAD_PATHS, 2)
		{
			uploads = None;
		}

		for at in 0..builds.len() {
			let (drv, _, secs, steps, needs) = BUILDS[at];
			if builds[at].ended {
				continue;
			}
			let Some(began) = builds[at].started else {
				let running = builds
					.iter()
					.filter(|b| b.started.is_some() && !b.ended)
					.count();
				if running < BUILDERS && needs.iter().all(|&n| builds[n].ended) {
					builds[at].started = Some(Instant::now());
					let span = builds[at].span.as_ref().expect("open");
					span.in_scope(|| ());
					span.pb_set_length(steps);
					span.pb_set_position(0);
					span.pb_set_message(PHASES[0]);
				}
				continue;
			};

			let frac = (began.elapsed().as_secs_f32() / secs).min(1.0);
			let pos = (frac * steps as f32) as u64;
			let phase = ((frac * PHASES.len() as f32) as usize).min(PHASES.len() - 1);
			let span = builds[at].span.clone().expect("open");
			span.pb_set_position(pos);
			if phase != builds[at].phase {
				builds[at].phase = phase;
				span.pb_set_message(PHASES[phase]);
			}

			if drv == "rustc-1.95.0" && !logged_lto && frac > 0.12 {
				logged_lto = true;
				span.in_scope(|| {
					info!(
						target: "nix::build",
						"Compiling 184 translation units with -O2 -flto=thin --sysroot=/nix/store/4v7k9x2q8m1p5n3r0c6j8h2w9y4b7f1d-glibc-2.42-dev"
					);
				});
			}
			if drv == "openssl-3.6.0" && !warned_long && frac > 0.25 {
				warned_long = true;
				span.in_scope(|| {
					warn!(
						target: "nix::build",
						"ssl/statem.c:412:17: \x1b[1;33mwarning:\x1b[0m 'SSL_CTX_use_PrivateKey_file' is deprecated [-Wdeprecated-declarations] in /nix/store/3v0f8c5cx3ihv2l0ncmb8zy5xg9bq1cd-openssl-3.6.0-dev/include/openssl/ssl.h"
					);
				});
			}
			if drv == "systemd-259" && !logged_fallback && frac > 0.35 {
				logged_fallback = true;
				span.in_scope(|| {
					warn!(
						target: "minihydra::schedule",
						"substituter attic.delta.rocks returned 503; falling back to cache.nixos.org"
					);
				});
			}

			if frac < 1.0 {
				continue;
			}

			if drv == "zstd-1.5.6" {
				span.in_scope(|| {
					error!(
						target: "nix::build",
						code = 101,
						"fixed-output hash mismatch\n  expected: sha256-K7gNU3sdo+OL0wNhqoVWhr3g6s1xYv72ol/pe/Unols=\n       got: sha256-9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b="
					);
				});
			} else if secs >= 4.8 {
				span.in_scope(
					|| info!(target: "nix::build", outputs = 2, "Registered built output in store"),
				);
			}
			builds[at].ended = true;
			deploy.pb_inc(1);
			builds[at].span = None;
		}

		// Queue two interactive prompts mid-run so the first shows `+1 waiting` in its header!
		if !cli.no_prompt && sign_prompt.is_none() && started.elapsed() >= Duration::from_secs(4) {
			sign_prompt = Some(spawn_prompt(
				Prompt {
					source: vec!["ssh host: eu-west-1".to_owned(), "gpg".to_owned()],
					title: "Sign".to_owned(),
					message:
						"Allow the remote host to sign the deployment manifest with your GPG key?"
							.to_owned(),
					details: vec![
						(
							"Key".to_owned(),
							"Yaroslav Bolyukin <iam@lach.pw>".to_owned(),
						),
						(
							"Fingerprint".to_owned(),
							"A1B2 C3D4 E5F6 7890 1234 5678 9ABC DEF0".to_owned(),
						),
					],
				},
				Question::Choice(
					["No", "Yes", "Yes for 5 minutes", "Yes until disconnect"]
						.map(str::to_owned)
						.to_vec(),
				),
			));
		}
		if !cli.no_prompt
			&& pass_prompt.is_none()
			&& started.elapsed() >= Duration::from_millis(4500)
		{
			pass_prompt = Some(spawn_prompt(
				Prompt {
					source: vec![
						"fleet".to_owned(),
						"git-askpass".to_owned(),
						"git.delta.rocks".to_owned(),
					],
					title: "Password".to_owned(),
					message:
						"Authentication is required to unlock deployment secrets for eu-west-1."
							.to_owned(),
					details: vec![
						("Host".to_owned(), "git.delta.rocks".to_owned()),
						("Account".to_owned(), "deploy-bot".to_owned()),
					],
				},
				Question::Text { echo: false },
			));
		}

		sleep(TICK).await;
	}

	if let Some(handle) = sign_prompt {
		match handle.await? {
			Ok(Answer::Chosen(0)) => warn!(target: "remowt::prompt", "Signing request denied"),
			Ok(Answer::Chosen(_)) => {
				info!(target: "remowt::prompt", "GPG signing request approved")
			}
			Ok(_) => {}
			Err(e) => warn!(target: "remowt::prompt", "Signing prompt skipped: {e}"),
		}
	}
	if let Some(handle) = pass_prompt {
		match handle.await? {
			Ok(Answer::Entered(secret)) => {
				info!(target: "fleet::askpass", len = secret.len(), "Unlocked deployment secrets");
			}
			Ok(_) => {}
			Err(e) => warn!(target: "fleet::askpass", "Password prompt skipped: {e}"),
		}
	}

	// Stage 3: Switch system profile.
	{
		let switch = info_span!(
			target: "fleet::switch",
			parent: &deploy,
			"switching",
			host = "eu-west-1"
		);
		let _g = switch.enter();
		sleep(Duration::from_millis(500)).await;
		info!(target: "fleet::switch", "Restarted nginx.service, postgresql.service, fleet-daemon.service");
	}

	drop(_deploy_entered);
	drop(deploy);
	Ok(())
}
