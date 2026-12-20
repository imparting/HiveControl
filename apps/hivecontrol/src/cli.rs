use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliCommand {
    SelfTest,
    Ui,
    MediaProbe,
    ConnectProbe {
        address: String,
        password: String,
        frames: u32,
    },
    Control {
        address: String,
        password: String,
    },
    Service,
    SessionWorker {
        config: String,
        stop_file: Option<String>,
    },
    ApplyAgentConfig {
        request: String,
    },
    Agent {
        listen: String,
        password: String,
    },
    Help,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CliError {
    #[error("unknown command: {0}")]
    UnknownCommand(String),
    #[error("unknown option: {0}")]
    UnknownOption(String),
    #[error("missing required option: {0}")]
    MissingOption(&'static str),
    #[error("option is missing a value: {0}")]
    MissingValue(String),
}

pub fn parse_args(args: &[String]) -> Result<CliCommand, CliError> {
    let Some(command) = args.first().map(String::as_str) else {
        return Ok(CliCommand::Ui);
    };
    match command {
        "self-test" if args.len() == 1 => Ok(CliCommand::SelfTest),
        "ui" if args.len() == 1 => Ok(CliCommand::Ui),
        "media-probe" if args.len() == 1 => Ok(CliCommand::MediaProbe),
        "connect-probe" => parse_connect_probe(&args[1..], false),
        "control" => parse_connect_probe(&args[1..], true),
        "service" if args.len() == 1 => Ok(CliCommand::Service),
        "service" => Err(CliError::UnknownOption(args[1].clone())),
        "session-worker" => parse_session_worker(&args[1..]),
        "apply-agent-config" => parse_apply_agent_config(&args[1..]),
        "media-probe" => Err(CliError::UnknownOption(args[1].clone())),
        "ui" => Err(CliError::UnknownOption(args[1].clone())),
        "self-test" => Err(CliError::UnknownOption(args[1].clone())),
        "help" | "--help" | "-h" => Ok(CliCommand::Help),
        "agent" => parse_agent(&args[1..]),
        other => Err(CliError::UnknownCommand(other.to_owned())),
    }
}

fn parse_session_worker(args: &[String]) -> Result<CliCommand, CliError> {
    let mut config = None;
    let mut stop_file = None;
    let mut index = 0;
    while index < args.len() {
        let option = &args[index];
        if option != "--config" && option != "--stop-file" {
            return Err(CliError::UnknownOption(option.clone()));
        }
        let value = args
            .get(index + 1)
            .ok_or_else(|| CliError::MissingValue(option.clone()))?
            .clone();
        if option == "--config" {
            config = Some(value);
        } else {
            stop_file = Some(value);
        }
        index += 2;
    }
    Ok(CliCommand::SessionWorker {
        config: config.ok_or(CliError::MissingOption("--config"))?,
        stop_file,
    })
}
fn parse_apply_agent_config(args: &[String]) -> Result<CliCommand, CliError> {
    let Some(option) = args.first() else {
        return Err(CliError::MissingOption("--request"));
    };
    if option != "--request" {
        return Err(CliError::UnknownOption(option.clone()));
    }
    let request = args
        .get(1)
        .ok_or_else(|| CliError::MissingValue("--request".into()))?
        .clone();
    if let Some(extra) = args.get(2) {
        return Err(CliError::UnknownOption(extra.clone()));
    }
    Ok(CliCommand::ApplyAgentConfig { request })
}
fn parse_connect_probe(args: &[String], control: bool) -> Result<CliCommand, CliError> {
    let mut address = None;
    let mut password = None;
    let mut frames = 1u32;
    let mut index = 0;
    while index < args.len() {
        let option = &args[index];
        let allowed = matches!(option.as_str(), "--address" | "--password")
            || (!control && option == "--frames");
        if !allowed {
            return Err(CliError::UnknownOption(option.clone()));
        }
        let value = args
            .get(index + 1)
            .ok_or_else(|| CliError::MissingValue(option.clone()))?
            .clone();
        match option.as_str() {
            "--address" => address = Some(value),
            "--password" => password = Some(value),
            "--frames" => {
                frames = value
                    .parse::<u32>()
                    .ok()
                    .filter(|count| *count > 0)
                    .ok_or_else(|| CliError::MissingValue("--frames".into()))?;
            }
            _ => unreachable!(),
        }
        index += 2;
    }
    let address = address.ok_or(CliError::MissingOption("--address"))?;
    let password = password.ok_or(CliError::MissingOption("--password"))?;
    Ok(if control {
        CliCommand::Control { address, password }
    } else {
        CliCommand::ConnectProbe {
            address,
            password,
            frames,
        }
    })
}
fn parse_agent(args: &[String]) -> Result<CliCommand, CliError> {
    let mut listen = None;
    let mut password = None;
    let mut index = 0;
    while index < args.len() {
        let option = &args[index];
        if !matches!(option.as_str(), "--listen" | "--password") {
            return Err(CliError::UnknownOption(option.clone()));
        }
        let value = args
            .get(index + 1)
            .ok_or_else(|| CliError::MissingValue(option.clone()))?
            .clone();
        match option.as_str() {
            "--listen" => listen = Some(value),
            "--password" => password = Some(value),
            _ => unreachable!(),
        }
        index += 2;
    }
    Ok(CliCommand::Agent {
        listen: listen.ok_or(CliError::MissingOption("--listen"))?,
        password: password.ok_or(CliError::MissingOption("--password"))?,
    })
}
