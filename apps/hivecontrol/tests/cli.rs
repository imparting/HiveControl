use hivecontrol::cli::{parse_args, CliCommand, CliError};

fn args(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

#[test]
fn no_arguments_launches_the_ui_for_double_click_startup() {
    assert_eq!(parse_args(&args(&[])).unwrap(), CliCommand::Ui);
}

#[test]
fn parses_self_test_and_agent_commands_without_external_parser() {
    assert_eq!(
        parse_args(&args(&["self-test"])).unwrap(),
        CliCommand::SelfTest
    );
    assert_eq!(parse_args(&args(&["ui"])).unwrap(), CliCommand::Ui);
    assert_eq!(
        parse_args(&args(&["media-probe"])).unwrap(),
        CliCommand::MediaProbe
    );
    assert_eq!(
        parse_args(&args(&[
            "agent",
            "--listen",
            "127.0.0.1:47810",
            "--password",
            "secret"
        ]))
        .unwrap(),
        CliCommand::Agent {
            listen: "127.0.0.1:47810".into(),
            password: "secret".into(),
        }
    );
}

#[test]
fn parses_connect_probe_target_and_password() {
    assert_eq!(
        parse_args(&args(&[
            "connect-probe",
            "--address",
            "127.0.0.1:47810",
            "--password",
            "secret",
        ]))
        .unwrap(),
        CliCommand::ConnectProbe {
            address: "127.0.0.1:47810".into(),
            password: "secret".into(),
            frames: 1,
        }
    );
    assert_eq!(
        parse_args(&args(&[
            "connect-probe",
            "--address",
            "127.0.0.1:47810",
            "--password",
            "secret",
            "--frames",
            "180",
        ]))
        .unwrap(),
        CliCommand::ConnectProbe {
            address: "127.0.0.1:47810".into(),
            password: "secret".into(),
            frames: 180,
        }
    );
}
#[test]
fn parses_control_window_target_and_password() {
    assert_eq!(
        parse_args(&args(&[
            "control",
            "--address",
            "127.0.0.1:47810",
            "--password",
            "secret"
        ]))
        .unwrap(),
        CliCommand::Control {
            address: "127.0.0.1:47810".into(),
            password: "secret".into(),
        }
    );
}
#[test]
fn parses_service_and_session_worker_commands() {
    assert_eq!(
        parse_args(&args(&["service"])).unwrap(),
        CliCommand::Service
    );
    assert_eq!(
        parse_args(&args(&["session-worker", "--config", "agent.json"])).unwrap(),
        CliCommand::SessionWorker {
            config: "agent.json".into(),
            stop_file: None,
        }
    );
    assert!(matches!(
        parse_args(&args(&["session-worker"])),
        Err(CliError::MissingOption("--config"))
    ));
    assert_eq!(
        parse_args(&args(&[
            "session-worker",
            "--config",
            "agent.json",
            "--stop-file",
            "stop.flag"
        ]))
        .unwrap(),
        CliCommand::SessionWorker {
            config: "agent.json".into(),
            stop_file: Some("stop.flag".into()),
        }
    );
}
#[test]
fn parses_elevated_agent_config_request() {
    assert_eq!(
        parse_args(&args(&["apply-agent-config", "--request", "request.json"])).unwrap(),
        CliCommand::ApplyAgentConfig {
            request: "request.json".into()
        }
    );
    assert!(matches!(
        parse_args(&args(&["apply-agent-config"])),
        Err(CliError::MissingOption("--request"))
    ));
    assert!(matches!(
        parse_args(&args(&["apply-agent-config", "--request"])),
        Err(CliError::MissingValue(_))
    ));
}
#[test]
fn agent_requires_both_listen_address_and_password() {
    assert!(matches!(
        parse_args(&args(&["agent", "--listen", "127.0.0.1:47810"])),
        Err(CliError::MissingOption("--password"))
    ));
    assert!(matches!(
        parse_args(&args(&["agent", "--password", "secret"])),
        Err(CliError::MissingOption("--listen"))
    ));
}

#[test]
fn unknown_commands_and_options_are_rejected() {
    assert!(matches!(
        parse_args(&args(&["bogus"])),
        Err(CliError::UnknownCommand(_))
    ));
    assert!(matches!(
        parse_args(&args(&["agent", "--wat"])),
        Err(CliError::UnknownOption(_))
    ));
}
