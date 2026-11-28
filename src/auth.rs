use std::fs;
use std::io::{IsTerminal, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use crate::{
    AppError, EXIT_AUTH, EXIT_OK,
    cli::{AuthArgs, AuthServiceKind},
    config, garmin, http, session, timefmt, withings,
};

pub(crate) fn run_auth(args: AuthArgs) -> Result<i32, AppError> {
    // Resolve the target service: `auth withings` / `auth garmin` run one
    // service alone; bare `auth` runs both, back-compatible (ADR-0006).
    let (options, service) = match args.service {
        Some(service) => service.into_parts(),
        None => (args.options, AuthServiceKind::Both),
    };

    let dir = config::resolve_config_dir(options.config_dir.as_deref())?;
    fs::create_dir_all(&dir).map_err(|error| {
        AppError::config(format!("could not create {}: {error}", dir.display()))
    })?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).map_err(|error| {
        AppError::config(format!("could not set 0700 permissions on {}: {error}", dir.display()))
    })?;

    let client = http::HttpClient::new(http::BaseUrls::from_env()).with_verbose(options.verbose);
    if options.verbose {
        eprintln!("[verbose] config dir: {}", dir.display());
        client.log_base_urls();
    }

    match service {
        AuthServiceKind::Both => {
            run_auth_withings(&client, &dir)?;
            run_auth_garmin(&client, &dir)?;
        }
        AuthServiceKind::Withings => run_auth_withings(&client, &dir)?,
        AuthServiceKind::Garmin => run_auth_garmin(&client, &dir)?,
    }

    println!(
        "auth: tokens stored in {} (plaintext, 0600); keep this file private",
        config::tokens_path(&dir).display()
    );
    Ok(EXIT_OK)
}

/// The Withings half of `auth`: credentials prompt (when missing), browser
/// OAuth code exchange, and a withings-only section replace of `tokens.json`
/// (ADR-0006, decisions 3–5).
fn run_auth_withings(client: &http::HttpClient, dir: &Path) -> Result<(), AppError> {
    // Load the config if one exists, else start from the skeleton. `auth
    // withings` tolerates empty credentials because it prompts for them next.
    let config_path = config::config_path(dir);
    let mut config =
        config::read_config_file(&config_path)?.unwrap_or_else(config::Config::skeleton);

    // One-time interactive Withings OAuth (ticket 05).
    if config.withings.client_id.trim().is_empty() {
        config.withings.client_id = prompt_line(
            "Withings client id (from the Withings developer portal): ",
            "auth withings",
        )?;
    }
    if config.withings.client_secret.trim().is_empty() {
        config.withings.client_secret = prompt_secret(
            "Withings client secret (from the Withings developer portal): ",
            "auth withings",
        )?;
    }
    config::write_config(&config_path, &config)?;

    let state = withings::generate_state();
    let authorize_url = withings::authorize_url(&config.withings.client_id, &state);
    println!("Open this URL in a browser and authorize the app:");
    println!("{authorize_url}");
    println!(
        "(If the browser reports a bad redirect URI, register this URI in the Withings developer portal: {})",
        withings::REDIRECT_URI
    );
    let _ = std::io::stdout().flush();

    let pasted = prompt_line(
        "Paste the redirect URL (or the bare code) your browser was sent to: ",
        "auth withings",
    )?;
    let code = withings::extract_code(&pasted, &state)?;

    let withings_tokens = withings::exchange_code(
        client,
        &config.withings.client_id,
        &config.withings.client_secret,
        &code,
    )?;

    // Read-modify-write: replace only the withings section of the shared
    // token file; the garmin section (if any) is left as loaded.
    let now = timefmt::now_epoch() as u64;
    update_tokens_section(dir, |tokens| {
        tokens.withings = config::WithingsTokens {
            access_token: withings_tokens.access_token,
            refresh_token: withings_tokens.refresh_token.unwrap_or_default(),
            expires_at: Some(now + withings_tokens.expires_in),
        };
    })?;

    println!("auth: Withings connected (scope: user.metrics).");
    Ok(())
}

/// The Garmin half of `auth`: username/password (+MFA) login and a
/// garmin-only section replace of `tokens.json`. Needs no config at all
/// (ADR-0006, decisions 3–5).
fn run_auth_garmin(client: &http::HttpClient, dir: &Path) -> Result<(), AppError> {
    // One-time interactive Garmin mobile-SSO login (ticket 06).
    let username = prompt_line("Garmin username (email): ", "auth garmin")?;
    let password = prompt_secret("Garmin password: ", "auth garmin")?;
    let service_ticket = match garmin::login(client, &username, &password)? {
        garmin::LoginOutcome::Success { service_ticket } => service_ticket,
        garmin::LoginOutcome::MfaRequired { method } => {
            let mut attempts = 0;
            loop {
                attempts += 1;
                if attempts > 3 {
                    return Err(AppError::new(
                        EXIT_AUTH,
                        "too many rejected MFA codes; re-run `auth garmin` to try again",
                    ));
                }
                let code = prompt_secret(
                    &format!("Garmin MFA code (sent via {method}): "),
                    "auth garmin",
                )?;
                match garmin::verify_mfa(client, &method, &code)? {
                    garmin::MfaOutcome::Ticket(ticket) => break ticket,
                    garmin::MfaOutcome::InvalidCode => {
                        eprintln!("auth: Garmin rejected that MFA code; try again");
                    }
                }
            }
        }
    };
    let garmin_tokens = garmin::exchange_service_ticket(client, &service_ticket)?;

    // Read-modify-write: replace only the garmin section of the shared token
    // file; the withings section (if any) is left as loaded.
    update_tokens_section(dir, |tokens| {
        tokens.garmin = config::GarminTokens {
            access_token: garmin_tokens.access_token,
            refresh_token: garmin_tokens.refresh_token.unwrap_or_default(),
            client_id: Some(garmin_tokens.client_id),
        };
    })?;

    println!("auth: Garmin connected.");
    Ok(())
}

/// Replace one section of the shared token document in place (ADR-0006).
fn update_tokens_section<F>(dir: &Path, replace: F) -> Result<(), AppError>
where
    F: FnOnce(&mut config::Tokens),
{
    let mut session = session::Session::load_or_default(dir)?;
    session.replace(replace);
    session.persist()
}

/// Read one line of operator input, prompting on stderr so stdout stays
/// report-only. Empty input (closed stdin) is an auth error. `retry` names
/// the command to re-run (e.g. `auth withings` or `auth garmin`).
fn prompt_line(label: &str, retry: &str) -> Result<String, AppError> {
    eprint!("{label}");
    std::io::stderr().flush().ok();
    let mut line = String::new();
    std::io::stdin()
        .read_line(&mut line)
        .map_err(|error| AppError::new(EXIT_AUTH, format!("could not read input: {error}")))?;
    let trimmed = line.trim().to_string();
    if trimmed.is_empty() {
        return Err(AppError::new(
            EXIT_AUTH,
            format!("no input provided (stdin closed); re-run `{retry}` to continue"),
        ));
    }
    Ok(trimmed)
}

/// Read a secret without exposing it on a terminal. Piped input stays
/// scriptable and is explicitly reported as unmasked on stderr.
fn prompt_secret(label: &str, retry: &str) -> Result<String, AppError> {
    let input = std::io::stdin();
    if input.is_terminal() {
        let config = rpassword::ConfigBuilder::new().password_feedback_mask('*').build();
        let secret = rpassword::prompt_password_with_config(label, config)
            .map_err(|error| AppError::new(EXIT_AUTH, format!("could not read input: {error}")))?;
        return validate_prompt_input(secret, retry);
    }

    eprint!("{label}");
    eprintln!("\nauth: stdin is not a terminal; input is being read unmasked");
    std::io::stderr().flush().ok();
    let mut line = String::new();
    input
        .read_line(&mut line)
        .map_err(|error| AppError::new(EXIT_AUTH, format!("could not read input: {error}")))?;
    validate_prompt_input(line, retry)
}

fn validate_prompt_input(line: String, retry: &str) -> Result<String, AppError> {
    let trimmed = line.trim().to_string();
    if trimmed.is_empty() {
        return Err(AppError::new(
            EXIT_AUTH,
            format!("no input provided (stdin closed); re-run `{retry}` to continue"),
        ));
    }
    Ok(trimmed)
}
