//! Checks of every step between the internet and this machine.

use std::process::ExitCode;
use std::time::Duration;

use ureq::Agent;

use crate::api::About;
use crate::client::{Client, Failure};
use crate::config::Config;
use crate::name::OWN;
use crate::relay;

const PATIENCE: Duration = Duration::from_secs(10);

/// Checks each step, prints a line about it with `print`, and fails if one of them did. A step
/// that needs one that failed is left out.
pub fn run(print: impl Fn(&str)) -> ExitCode {
    let failed = std::cell::Cell::new(false);
    let report = |step: &str, outcome: Result<String, String>| match outcome {
        Ok(found) => print(&format!("ok      {step}: {found}")),
        Err(error) => {
            failed.set(true);
            print(&format!("failed  {step}: {error}"));
        }
    };
    check(report);
    match failed.get() {
        true => ExitCode::FAILURE,
        false => ExitCode::SUCCESS,
    }
}

fn check(report: impl Fn(&str, Result<String, String>)) {
    let config = match Config::find() {
        Ok(config) => config,
        Err(error) => return report("config", Err(error)),
    };
    let keeper = &config.keeper;
    report("config", Ok(format!("{keeper}, from {}", config.source)));

    let client = Client::new(keeper);
    let about = match client.about() {
        Ok(about) => about,
        Err(failure @ Failure::Unreachable { .. }) => {
            return report("keeper", Err(failure.to_string()));
        }
        Err(failure @ Failure::Refused { .. }) => {
            report("keeper", Ok("it answers".to_owned()));
            return report("access", Err(failure.to_string()));
        }
    };
    report(
        "keeper",
        Ok(format!("it answers, version {}", about.version)),
    );
    report(
        "access",
        Ok(format!("it lets this machine in as {}", about.node)),
    );
    report("relay", reached(&config, &client));
    let About {
        zone, tailnet_zone, ..
    } = about;
    report("public side", stands(&zone));
    if let Some(tailnet) = tailnet_zone.filter(|tailnet| *tailnet != zone) {
        report("tailnet side", stands(&tailnet));
    }
}

/// Whether the keeper reaches a port a relay would take.
fn reached(config: &Config, client: &Client) -> Result<String, String> {
    let path = relay::path(&config.keeper).map_err(|failure| failure.to_string())?;
    // the system accepts connections as long as this listens
    let listener = relay::listen(path.here, config.ports)?;
    let address = listener.local_addr().map_err(|error| error.to_string())?;
    client
        .dial(address.port())
        .map_err(|failure| failure.to_string())?;
    Ok(format!("the keeper reaches {address}"))
}

/// Whether the keeper's own name in `zone` answers over https.
fn stands(zone: &str) -> Result<String, String> {
    let url = format!("https://{OWN}.{zone}/");
    let agent: Agent = Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .timeout_global(Some(PATIENCE))
        .build()
        .new_agent();
    let answer = agent.get(&url).call().map_err(|error| {
        format!(
            "{url} doesn't answer: {error}. check the dns record of *.{zone}, and the \
             certificate and the route of the proxy it leads to"
        )
    })?;
    match answer.status().as_u16() {
        200 => Ok(format!("{url} answers")),
        status => Err(format!(
            "{url} answers {status}, so something else is there. have the proxy that *.{zone} \
             leads to send it on to the keeper's"
        )),
    }
}
