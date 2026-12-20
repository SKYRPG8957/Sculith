use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::Path,
};

use sculith_config::SculithConfig;
use toml::{Table, Value};

use super::{FILE_NAME, LoadMode, MAX_SIMULATION_DISTANCE, Properties, advanced, template};

const MAX_SETTINGS_BYTES: u64 = 1024 * 1024;
const LEGACY_NAMES: [&str; 2] = ["sculith.toml", "pumpkin.toml"];

pub fn load(dir: &Path, mode: LoadMode) -> io::Result<SculithConfig> {
    let path = dir.join(FILE_NAME);
    let original = read(&path)?;
    let properties = original
        .as_deref()
        .map(|text| Properties::parse(&path, text))
        .transpose()?
        .unwrap_or_default();
    if properties.versioned {
        return evaluate(&path, properties, Table::new());
    }

    let legacy = read_legacy(dir)?;
    let defaults = legacy
        .as_ref()
        .map(|(name, text)| advanced::parse_legacy(&dir.join(name), text))
        .transpose()?
        .unwrap_or_default();
    let config = evaluate(&path, properties, defaults)?;
    if matches!(mode, LoadMode::Check) {
        return Ok(config);
    }

    let expected = encode(&config)?;
    let mut output = template(&config);
    let skeleton = evaluate(&path, Properties::parse(&path, &output)?, Table::new())?;
    let extra = differences(&expected, &encode(&skeleton)?);
    if !extra.is_empty() {
        output.push_str("\n# Advanced settings\n");
        output.push_str(&advanced::render(&extra)?);
    }
    if output.len() as u64 > MAX_SETTINGS_BYTES {
        return Err(config_error(&path, "migrated settings exceed 1 MiB"));
    }
    let migrated = evaluate(&path, Properties::parse(&path, &output)?, Table::new())?;
    if encode(&migrated)? != expected {
        return Err(config_error(
            &path,
            "settings could not be migrated without changing values",
        ));
    }

    if let Some((name, text)) = &legacy {
        backup(dir, name, text)?;
    }
    if let Some(text) = &original {
        backup(dir, FILE_NAME, text)?;
    }

    let mut pending = tempfile::NamedTempFile::new_in(dir)?;
    pending.write_all(output.as_bytes())?;
    pending.as_file().sync_all()?;
    if original.is_none() {
        match pending.persist_noclobber(&path) {
            Ok(_) => {}
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                return read_existing(&path);
            }
            Err(error) => return Err(error.error),
        }
    } else {
        if read(&path)? != original {
            return Err(config_error(
                &path,
                "settings changed during migration; try again",
            ));
        }
        pending.persist(&path).map_err(|error| error.error)?;
    }

    if let Some((name, text)) = &legacy {
        let retired = dir.join(name);
        if read(&retired).is_ok_and(|current| current.as_ref() == Some(text))
            && let Err(error) = fs::remove_file(&retired)
        {
            report_retired_file(&retired, &error);
        }
    }
    Ok(migrated)
}

fn read_existing(path: &Path) -> io::Result<SculithConfig> {
    let text = read(path)?.ok_or_else(|| config_error(path, "settings changed; try again"))?;
    let properties = Properties::parse(path, &text)?;
    if !properties.versioned {
        return Err(config_error(path, "settings changed; try again"));
    }
    evaluate(path, properties, Table::new())
}

fn read_legacy(dir: &Path) -> io::Result<Option<(&'static str, String)>> {
    for name in LEGACY_NAMES {
        if let Some(text) = read(&dir.join(name))? {
            return Ok(Some((name, text)));
        }
    }
    Ok(None)
}

fn read(path: &Path) -> io::Result<Option<String>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(io::Error::new(
                error.kind(),
                format!("{}: {error}", path.display()),
            ));
        }
    };
    let mut contents = String::new();
    file.take(MAX_SETTINGS_BYTES + 1)
        .read_to_string(&mut contents)
        .map_err(|error| io::Error::new(error.kind(), format!("{}: {error}", path.display())))?;
    if contents.len() as u64 > MAX_SETTINGS_BYTES {
        return Err(config_error(path, "settings exceed 1 MiB"));
    }
    Ok(Some(contents))
}

fn backup(dir: &Path, name: &str, original: &str) -> io::Result<()> {
    let mut file = tempfile::Builder::new()
        .prefix(&format!("{name}.before-"))
        .suffix(".bak")
        .tempfile_in(dir)?;
    file.write_all(original.as_bytes())?;
    file.as_file().sync_all()?;
    file.keep().map_err(|error| error.error)?;
    Ok(())
}

#[expect(clippy::print_stderr, reason = "server logging has not started")]
fn report_retired_file(path: &Path, error: &io::Error) {
    eprintln!(
        "Legacy settings file {} could not be retired: {error}",
        path.display()
    );
}

fn evaluate(
    path: &Path,
    mut properties: Properties,
    mut settings: Table,
) -> io::Result<SculithConfig> {
    merge(&mut settings, std::mem::take(&mut properties.engine));
    let mut config = advanced::decode(path, &settings)?;
    if cfg!(all(windows, target_arch = "x86_64"))
        && settings
            .get("update_checker")
            .and_then(Value::as_table)
            .is_none_or(|table| !table.contains_key("enabled"))
    {
        config.advanced.update_checker.enabled = true;
    }
    properties.apply(&mut config);
    validate(path, &config)?;
    Ok(config)
}

fn merge(settings: &mut Table, overlay: Table) {
    for (name, value) in overlay {
        match (settings.get_mut(&name), value) {
            (Some(Value::Table(base)), Value::Table(extra)) => merge(base, extra),
            (_, value) => {
                settings.insert(name, value);
            }
        }
    }
}

fn encode(config: &SculithConfig) -> io::Result<Table> {
    Table::try_from(config).map_err(|_| io::Error::other("could not serialize the settings"))
}

fn differences(expected: &Table, defaults: &Table) -> Table {
    expected
        .iter()
        .filter_map(|(name, value)| {
            let difference = match (value, defaults.get(name)) {
                (Value::Table(left), Some(Value::Table(right))) => {
                    let nested = differences(left, right);
                    if nested.is_empty() {
                        return None;
                    }
                    Value::Table(nested)
                }
                (_, Some(default)) if value == default => return None,
                _ => value.clone(),
            };
            Some((name.clone(), difference))
        })
        .collect()
}

fn validate(path: &Path, config: &SculithConfig) -> io::Result<()> {
    let net = &config.advanced.networking;
    config
        .roles
        .validate(net)
        .map_err(|error| config_error(path, &error.to_string()))?;
    let transport = &net.bedrock.nethernet;
    if transport.external_ip.is_some() && transport.public_host.is_some() {
        return Err(config_error(
            path,
            "choose one public address in server-public-ip or engine.networking.bedrock.nethernet.external_ip",
        ));
    }
    if net.java.keep_alive_time == 0 {
        return Err(config_error(path, "Java keep-alive time must be positive"));
    }
    if net.java.online_mode && !net.java.encryption {
        return Err(config_error(path, "Java online mode requires encryption"));
    }
    if config.basic.allow_chat_reports && !net.java.online_mode {
        return Err(config_error(path, "chat reports require Java online mode"));
    }
    for (view, simulation) in [
        (net.bedrock.view_distance, net.bedrock.simulation_distance),
        (net.java.view_distance, net.java.simulation_distance),
    ] {
        if !(2..=64).contains(&view.get()) {
            return Err(config_error(path, "view distance must be between 2 and 64"));
        }
        if simulation.get() > MAX_SIMULATION_DISTANCE {
            return Err(config_error(
                path,
                "simulation distance exceeds the supported limit",
            ));
        }
    }
    Ok(())
}

fn config_error(path: &Path, reason: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("{}: {reason}", path.display()),
    )
}
