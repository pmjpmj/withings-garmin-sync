use crate::{
    AppError, DEFAULT_WINDOW_SECS, EXIT_AUTH, EXIT_CONFIG, EXIT_METRIC_FAILURE, EXIT_OK,
    EXIT_USAGE, Metric,
    cli::{self, MetricScope, SyncArgs},
    config, garmin, http, ntfy, session, timefmt, transform, withings,
};

/// Scope membership and the Withings meastype mapping for one run
/// (ADR-0005).
impl MetricScope {
    /// Metrics included in this run, in stable report and query order.
    fn metrics(self) -> Vec<Metric> {
        match self {
            MetricScope::Weight => vec![Metric::Weight],
            MetricScope::Bp => vec![Metric::BloodPressure],
            MetricScope::All => Metric::ALL.to_vec(),
        }
    }

    /// The Withings meastype set this scope requests.
    fn meastypes(self) -> String {
        self.metrics().iter().map(|metric| metric.meastypes()).collect::<Vec<_>>().join(",")
    }
}

/// One metric's resolved lower bound for a sync run (ADR-0008).
struct MetricBound {
    /// The Withings `startdate` this metric's window needs: `floor + 1` when
    /// floored (strictly newer), else the flag or rolling value.
    epoch: i64,
    /// Client-side keep filter: drop readings with `epoch < keep_from`.
    /// Always set for floor-derived bounds (so a fake or real server never
    /// re-delivers the last-written measurement); rolling bounds filter only
    /// when a combined read started earlier than them.
    keep_from: Option<i64>,
}

impl MetricBound {
    fn resolve(
        floor: Option<i64>,
        since_flag: Option<i64>,
        until_flag: Option<i64>,
        now: i64,
    ) -> Self {
        if let Some(since) = since_flag {
            // An explicit flag bounds the window by itself (ADR-0001); the
            // floor plays no part and nothing is filtered client-side.
            return MetricBound { epoch: since, keep_from: None };
        }
        if until_flag.is_some() {
            // `--until` alone means "from the beginning" (ADR-0001).
            return MetricBound { epoch: 0, keep_from: None };
        }
        match floor {
            Some(floor) => MetricBound { epoch: floor + 1, keep_from: Some(floor + 1) },
            None => MetricBound { epoch: now - DEFAULT_WINDOW_SECS, keep_from: None },
        }
    }
}

/// The flag-free report label for one metric's bound: its floor in the
/// canonical RFC 3339 UTC form (ADR-0009), or the rolling bootstrap.
fn floor_label(name: &str, floor: Option<i64>) -> String {
    match floor {
        Some(floor) => format!("{name} floor {}", timefmt::format_floor(floor)),
        None => "last 24 hours".to_string(),
    }
}

pub(crate) fn run_sync(cli_args: SyncArgs) -> Result<i32, AppError> {
    // Resolve the metric scope: `sync weight` / `sync bp` / `sync all`;
    // bare `sync` is `all` (ADR-0005). `args` becomes the chosen flag set.
    let (args, scope) = match cli_args.metric {
        Some(metric) => metric.into_parts(),
        None => (cli_args.options, MetricScope::All),
    };
    let dir = config::resolve_config_dir(args.config_dir.as_deref())?;

    // Parse first so valid ntfy settings can report later config validation
    // errors. A malformed file cannot be trusted to provide notifier settings.
    let config_path = config::config_path(&dir);
    let parsed_config = config::read_config_file(&config_path)
        .map_err(|error| {
            if error.message.starts_with("invalid config at ") {
                AppError::config(format!("{}; run `auth` first", error.message))
            } else {
                error
            }
        })?
        .ok_or_else(|| {
            AppError::config(format!(
                "config not found at {}; run `auth` first",
                config_path.display()
            ))
        })?;
    let notifier = if args.use_ntfy {
        Some(
            parsed_config
                .ntfy
                .as_ref()
                .filter(|settings| !settings.topic.trim().is_empty())
                .ok_or_else(|| {
                    AppError::config(
                        "--use-ntfy requires [ntfy] with a non-empty topic in config.toml",
                    )
                })?
                .clone(),
        )
    } else {
        None
    };
    let mut config = match config::validate_config(parsed_config, &config_path) {
        Ok(config) => config,
        Err(error) => {
            if let Some(notifier) = &notifier {
                notify_failure(notifier, failure_category(error.code));
            }
            return Err(error);
        }
    };
    let result = run_sync_loaded(args, scope, dir, &mut config);
    if let Some(notifier) = notifier {
        let detail = match &result {
            Ok(outcome) if outcome.code != EXIT_OK => {
                outcome.failure_detail.as_deref().unwrap_or("sync failed")
            }
            Err(error) => failure_category(error.code),
            _ => "",
        };
        if !detail.is_empty() {
            notify_failure(&notifier, detail);
        }
    }
    result.map(|outcome| outcome.code)
}

fn notify_failure(config: &config::NtfyConfig, detail: &str) {
    if let Err(error) = ntfy::notify(config, detail) {
        eprintln!("warning: could not send ntfy notification: {error}");
    }
}

struct SyncOutcome {
    code: i32,
    failure_detail: Option<String>,
}

fn failure_category(code: i32) -> &'static str {
    match code {
        EXIT_METRIC_FAILURE => "sync failed (exit code 1)",
        EXIT_USAGE => "sync failed: invalid sync options or date window (exit code 2)",
        EXIT_CONFIG => "sync failed: configuration or token problem (exit code 3)",
        EXIT_AUTH => "sync failed: authentication problem (exit code 4)",
        _ => "sync failed",
    }
}

fn run_sync_loaded(
    args: cli::SyncOptions,
    scope: MetricScope,
    dir: std::path::PathBuf,
    config: &mut config::Config,
) -> Result<SyncOutcome, AppError> {
    let metrics = scope.metrics();
    let include_weight = metrics.contains(&Metric::Weight);
    let include_bp = metrics.contains(&Metric::BloodPressure);
    let mut session = session::Session::load(&dir)?;
    let tokens = session.tokens();
    if tokens.withings.access_token.trim().is_empty()
        || tokens.garmin.access_token.trim().is_empty()
        || tokens.garmin.client_id.as_deref().unwrap_or("").trim().is_empty()
    {
        return Err(AppError::config(format!(
            "tokens at {} are incomplete; run `auth` first",
            config::tokens_path(&dir).display()
        )));
    }

    let client = http::HttpClient::new(http::BaseUrls::from_env()).with_verbose(args.verbose);
    let dry_run = !args.apply;
    let _ = args.dry_run; // `--dry-run` is the default and conflicts with `--apply`.

    if args.verbose {
        eprintln!("[verbose] config dir: {}", dir.display());
        client.log_base_urls();
    }

    // Refresh an expired Withings access token before reads begin; a rejected
    // refresh is an auth failure (exit 4) and aborts the run.
    session.refresh_withings_if_expiring(
        &client,
        &config.withings.client_id,
        &config.withings.client_secret,
    )?;

    // Resolve the sync window per metric (ADR-0008): `--since`/`--until`
    // flags win, then the metric's machine-updated floor (`sync.weight.since`
    // / `sync.bp.since`, read strictly newer), then the built-in rolling
    // last 24 hours (the bootstrap for a metric with no floor yet).
    let now = timefmt::now_epoch();
    let until_flag = args.until.as_deref().map(timefmt::parse_date).transpose()?;
    let until = until_flag.unwrap_or(now);
    let since_flag = args.since.as_deref().map(timefmt::parse_date).transpose()?;
    if let (Some(since), Some(until)) = (since_flag, until_flag)
        && since > until
    {
        return Err(AppError::new(
            EXIT_USAGE,
            format!("invalid window: --since {since} is after --until {until}"),
        ));
    }

    // A stored floor ahead of the local clock never advances: the monotonic
    // guard (ADR-0010) refuses to lower it, so that metric's strictly-newer
    // reads see nothing forever and every run reports 0 written / 0 skipped
    // / 0 failed while exiting clean. The only remedy is a hand-lowered
    // floor, so warn up front — scoped to the metrics this run touches
    // (ADR-0005) — instead of failing silently.
    for (name, key, floor, included) in [
        ("weight", "sync.weight.since", config.sync.weight.since, include_weight),
        ("bp", "sync.bp.since", config.sync.bp.since, include_bp),
    ] {
        if !included {
            continue;
        }
        let Some(floor) = floor else {
            continue;
        };
        if floor > now {
            eprintln!(
                "warning: {name} floor {} is in the future; sync will not advance it — \
                 hand-lower {key} in config.toml to resume {name} sync",
                timefmt::format_floor(floor)
            );
        }
    }

    let weight_bound =
        MetricBound::resolve(config.sync.floor(Metric::Weight), since_flag, until_flag, now);
    let bp_bound =
        MetricBound::resolve(config.sync.floor(Metric::BloodPressure), since_flag, until_flag, now);

    let window_label = if since_flag.is_none() && until_flag.is_none() {
        match scope {
            MetricScope::Weight => floor_label("weight", config.sync.weight.since),
            MetricScope::Bp => floor_label("bp", config.sync.bp.since),
            MetricScope::All
                if config.sync.weight.since.is_none() && config.sync.bp.since.is_none() =>
            {
                "last 24 hours".to_string()
            }
            MetricScope::All => format!(
                "{}, {}",
                floor_label("weight", config.sync.weight.since),
                floor_label("bp", config.sync.bp.since)
            ),
        }
    } else {
        match (since_flag, until_flag) {
            (Some(_), Some(_)) => {
                format!("{}..{}", args.since.as_deref().unwrap(), args.until.as_deref().unwrap())
            }
            (Some(_), None) => format!("{}..now", args.since.as_deref().unwrap()),
            (None, Some(_)) => format!("..{}", args.until.as_deref().unwrap()),
            (None, None) => "last 24 hours".to_string(),
        }
    };

    // Read the window from Withings once, scoped to the metric(s) in play
    // (ADR-0005): a single-metric run never fetches the other metric. The
    // combined run reads at the earliest per-metric bound and filters each
    // metric client-side to its own bound (ADR-0008). A mid-read auth
    // rejection refreshes the token once and retries (ADR-0007).
    let read_start = match (include_weight, include_bp) {
        (true, true) => weight_bound.epoch.min(bp_bound.epoch),
        (true, false) => weight_bound.epoch,
        (false, true) => bp_bound.epoch,
        (false, false) => unreachable!("a sync scope always includes at least one metric"),
    };
    // A bound newer than the upper bound (e.g. a floor slightly in the
    // future after clock skew) reads nothing rather than sending Withings
    // an inverted window; with no request fired there is no query
    // timestamp, so nothing can advance (ADR-0010).
    let mut groups = Vec::new();
    let mut query_ts: Option<i64> = None;
    if read_start <= until {
        let read = session.recover_withings(
            &client,
            &config.withings.client_id,
            &config.withings.client_secret,
            |t| withings::read_measures(&client, t, read_start, until_flag, &scope.meastypes()),
        )?;
        groups = read.groups;
        query_ts = Some(read.query_ts);
    }
    let (weights, bps, skips) = transform::transform(groups);

    // Each metric keeps only readings at or after its own resolved bound. A
    // floor bound is always filtered (strictly newer: `floor + 1`), so the
    // last-written measurement is never re-processed; a rolling bound is
    // filtered only when the combined read started earlier than it.
    let weight_keep_from = if include_weight {
        weight_bound
            .keep_from
            .or_else(|| (weight_bound.epoch > read_start).then_some(weight_bound.epoch))
    } else {
        None
    };
    let bp_keep_from = if include_bp {
        bp_bound.keep_from.or_else(|| (bp_bound.epoch > read_start).then_some(bp_bound.epoch))
    } else {
        None
    };
    let weights: Vec<transform::WeightReading> = weights
        .into_iter()
        .filter(|w| weight_keep_from.is_none_or(|bound| w.epoch >= bound))
        .collect();
    let bps: Vec<transform::BpReading> =
        bps.into_iter().filter(|b| bp_keep_from.is_none_or(|bound| b.epoch >= bound)).collect();
    let skips: Vec<transform::Skip> = skips
        .into_iter()
        .filter(|skip| match skip.metric {
            Metric::Weight => weight_keep_from.is_none_or(|bound| skip.epoch >= bound),
            Metric::BloodPressure => bp_keep_from.is_none_or(|bound| skip.epoch >= bound),
        })
        .collect();

    for skip in &skips {
        eprintln!(
            "warning: skipping {} reading at {}: {}",
            match skip.metric {
                Metric::Weight => "weight",
                Metric::BloodPressure => "blood-pressure",
            },
            timefmt::local_ms(skip.epoch),
            skip.reason
        );
    }

    if dry_run {
        match scope {
            MetricScope::All => println!(
                "dry-run ({window_label}): would write {} weight and {} blood-pressure measurements",
                weights.len(),
                bps.len()
            ),
            MetricScope::Weight => println!(
                "dry-run ({window_label}): would write {} weight measurements",
                weights.len()
            ),
            MetricScope::Bp => println!(
                "dry-run ({window_label}): would write {} blood-pressure measurements",
                bps.len()
            ),
        }
        for weight in &weights {
            println!("  weight: {} kg at {}", weight.kg, timefmt::local_ms(weight.epoch));
        }
        for bp in &bps {
            let pulse_part = bp.pulse.map(|p| format!(" (pulse {p})")).unwrap_or_default();
            println!(
                "  blood-pressure: {}/{}{} at {}",
                bp.systolic,
                bp.diastolic,
                pulse_part,
                timefmt::local_ms(bp.epoch)
            );
        }
        // `summary:` names the metric(s) in play (ADR-0005, decision 6).
        match scope {
            MetricScope::All => println!("summary: dry-run complete"),
            MetricScope::Weight => println!("summary: weight dry-run complete"),
            MetricScope::Bp => println!("summary: blood-pressure dry-run complete"),
        }
        return Ok(SyncOutcome { code: EXIT_OK, failure_detail: None });
    }

    // Apply: write each metric independently; one failing does not block the
    // other. A 401 refreshes the Garmin DI token once and retries.
    // Weight has no skip path today (transform either emits a reading or
    // stays silent on it), so this count is 0; it keeps the weight report
    // line's "skipped" slot explicit rather than magic.
    let weight_skips = skips.iter().filter(|s| s.metric == Metric::Weight).count();
    let bp_skips = skips.iter().filter(|s| s.metric == Metric::BloodPressure).count();

    let mut weight_failed = 0usize;
    let mut bp_failed = 0usize;
    if include_weight {
        for weight in &weights {
            let payload = garmin::weight_payload(
                &timefmt::local_ms(weight.epoch),
                &timefmt::gmt_ms(weight.epoch),
                weight.kg,
            );
            match session.recover_garmin(&client, |t| garmin::write_weight(&client, t, &payload)) {
                Ok(()) => {}
                Err(error) if error.code == EXIT_AUTH => return Err(error),
                Err(error) => {
                    eprintln!("error: weight write failed: {}", error.message);
                    weight_failed += 1;
                }
            }
        }
    }
    if include_bp {
        for bp in &bps {
            let payload = garmin::bp_payload(
                &timefmt::local_ms(bp.epoch),
                &timefmt::gmt_ms(bp.epoch),
                bp.systolic,
                bp.diastolic,
                bp.pulse,
            );
            match session
                .recover_garmin(&client, |t| garmin::write_blood_pressure(&client, t, &payload))
            {
                Ok(()) => {}
                Err(error) if error.code == EXIT_AUTH => return Err(error),
                Err(error) => {
                    eprintln!("error: blood-pressure write failed: {}", error.message);
                    bp_failed += 1;
                }
            }
        }
    }

    let weight_written = weights.len().saturating_sub(weight_failed);
    let bp_written = bps.len().saturating_sub(bp_failed);
    let any_failed = weight_failed > 0 || bp_failed > 0;

    // Floor advancement (ADR-0010, amending ADR-0008): on a clean flag-free
    // apply, each included metric's floor advances to the Withings query
    // timestamp — the enddate actually sent, captured at the moment the
    // request fired — with a monotonic guard (never lower than the current
    // floor). Failed writes still block that metric (per-metric
    // all-or-nothing); skips are not failures. A floorless metric gains a
    // floor on its first clean flag-free apply. Flag-driven applies and
    // inverted windows (no request fired) advance nothing. The whole config
    // is rewritten through the existing 0600 write path; a config-write
    // failure after the apply warns and leaves the floors unadvanced
    // without changing the run's reported outcome.
    let flag_free = since_flag.is_none() && until_flag.is_none();
    let mut floors_moved: Vec<(&'static str, i64)> = Vec::new();
    if flag_free && let Some(query_ts) = query_ts {
        for (metric, failed) in
            [(Metric::Weight, weight_failed), (Metric::BloodPressure, bp_failed)]
        {
            if !scope.metrics().contains(&metric) || failed > 0 {
                continue;
            }
            if config.sync.advance_floor(metric, query_ts) {
                floors_moved
                    .push((if metric == Metric::Weight { "weight" } else { "bp" }, query_ts));
            }
        }
    }
    if !floors_moved.is_empty()
        && let Err(error) = config::write_config(&config::config_path(&dir), config)
    {
        eprintln!(
            "warning: could not write config after the apply: {}; \
                 the sync floors did not advance and the next run may re-read this window",
            error.message
        );
        floors_moved.clear();
    }
    // The report notes an advancement per metric, only when that metric's
    // floor actually moved and was persisted (ADR-0010).
    let weight_note = floors_moved
        .iter()
        .find(|(name, _)| *name == "weight")
        .map(|(_, ts)| format!(" — floor advanced to {}", timefmt::format_floor(*ts)));
    let bp_note = floors_moved
        .iter()
        .find(|(name, _)| *name == "bp")
        .map(|(_, ts)| format!(" — floor advanced to {}", timefmt::format_floor(*ts)));

    // Reporting is metric-aware (ADR-0005): a single-metric run reports only
    // its own metric and names it in the summary. Exit codes are unchanged.
    match scope {
        MetricScope::All => {
            println!(
                "apply ({window_label}): weight: {weight_written} written, {weight_skips} skipped, {weight_failed} failed{}",
                weight_note.as_deref().unwrap_or("")
            );
            println!(
                "apply ({window_label}): blood-pressure: {bp_written} written, {bp_skips} skipped, {bp_failed} failed{}",
                bp_note.as_deref().unwrap_or("")
            );
            if any_failed {
                println!("summary: 1 metric(s) failed");
                Ok(SyncOutcome {
                    code: EXIT_METRIC_FAILURE,
                    failure_detail: Some(format!(
                        "sync failed: weight {weight_failed} failed, blood-pressure {bp_failed} failed"
                    )),
                })
            } else {
                println!("summary: all metrics synced");
                Ok(SyncOutcome { code: EXIT_OK, failure_detail: None })
            }
        }
        MetricScope::Weight => {
            println!(
                "apply ({window_label}): weight: {weight_written} written, {weight_skips} skipped, {weight_failed} failed{}",
                weight_note.as_deref().unwrap_or("")
            );
            if any_failed {
                println!("summary: weight failed");
                Ok(SyncOutcome {
                    code: EXIT_METRIC_FAILURE,
                    failure_detail: Some(format!("sync failed: weight {weight_failed} failed")),
                })
            } else {
                println!("summary: weight synced");
                Ok(SyncOutcome { code: EXIT_OK, failure_detail: None })
            }
        }
        MetricScope::Bp => {
            println!(
                "apply ({window_label}): blood-pressure: {bp_written} written, {bp_skips} skipped, {bp_failed} failed{}",
                bp_note.as_deref().unwrap_or("")
            );
            if any_failed {
                println!("summary: blood-pressure failed");
                Ok(SyncOutcome {
                    code: EXIT_METRIC_FAILURE,
                    failure_detail: Some(format!("sync failed: blood-pressure {bp_failed} failed")),
                })
            } else {
                println!("summary: blood-pressure synced");
                Ok(SyncOutcome { code: EXIT_OK, failure_detail: None })
            }
        }
    }
}
