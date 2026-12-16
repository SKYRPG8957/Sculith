use std::{
    fmt::{self, Write as _},
    io,
    path::Path,
};

use sculith_config::SculithConfig;
use toml::{Table, Value};
use toml_writer::{TomlStringBuilder, TomlWrite as _};

pub(super) const VERSION_KEY: &str = "config-version";
pub(super) const VERSION: &str = "1";
pub(super) const PREFIX: &str = "engine.";

pub(super) fn parse_legacy(path: &Path, raw: &str) -> io::Result<Table> {
    toml::from_str(raw).map_err(|error: toml::de::Error| {
        let line = error.span().map_or(1, |span| row_at(raw, span.start) + 1);
        invalid(path, line, "malformed legacy TOML")
    })
}

pub(super) fn parse_engine(path: &Path, lines: &[(usize, &str)]) -> io::Result<Table> {
    let mut document = String::new();
    for &(line, text) in lines {
        let assignment = text
            .strip_prefix(PREFIX)
            .ok_or_else(|| invalid(path, line, "expected an engine property"))?
            .trim_start();
        // Each assignment must stand on its own. This excludes table headers
        // and prevents an unterminated multiline value from swallowing other keys.
        if assignment.starts_with(['[', '#'])
            || !assignment.contains('=')
            || toml::from_str::<Table>(assignment).is_err()
        {
            return Err(invalid(
                path,
                line,
                "expected a dotted key and a TOML value",
            ));
        }
        document.push_str(assignment);
        document.push('\n');
    }
    // Parsing the combined assignments detects duplicate keys and conflicts
    // between an inline table and a separate assignment into that table.
    toml::from_str(&document).map_err(|error: toml::de::Error| {
        let row = error.span().map_or(0, |span| row_at(&document, span.start));
        let line = lines
            .get(row)
            .or_else(|| lines.last())
            .map_or(1, |entry| entry.0);
        invalid(path, line, "duplicate or conflicting engine property")
    })
}

pub(super) fn decode(path: &Path, tree: &Table) -> io::Result<SculithConfig> {
    Value::Table(tree.clone()).try_into().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}: a setting has an invalid type or value", path.display()),
        )
    })
}

pub(super) fn render(tree: &Table) -> io::Result<String> {
    let mut output = String::new();
    render_entries(&mut output, &mut PREFIX.to_string(), tree)
        .map_err(|_| io::Error::other("could not encode engine settings"))?;
    Ok(output)
}

fn row_at(text: &str, byte_offset: usize) -> usize {
    text.as_bytes()[..byte_offset.min(text.len())]
        .split(|&byte| byte == b'\n')
        .count()
        - 1
}

fn invalid(path: &Path, line: usize, reason: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("{}:{line}: {reason}", path.display()),
    )
}

fn render_entries(output: &mut String, prefix: &mut String, table: &Table) -> fmt::Result {
    for (key, value) in table {
        let prefix_len = prefix.len();
        write_key(prefix, key)?;
        if let Value::Table(table) = value
            && !table.is_empty()
        {
            prefix.push('.');
            render_entries(output, prefix, table)?;
        } else {
            output.write_str(prefix)?;
            output.keyval_sep()?;
            write_value(output, value)?;
            output.newline()?;
        }
        prefix.truncate(prefix_len);
    }
    Ok(())
}

fn write_key(output: &mut String, key: &str) -> fmt::Result {
    if !key.is_empty()
        && key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        output.write_str(key)
    } else {
        output.value(TomlStringBuilder::new(key).as_basic())
    }
}

fn write_value(output: &mut String, value: &Value) -> fmt::Result {
    match value {
        Value::String(value) => output.value(TomlStringBuilder::new(value).as_basic()),
        Value::Boolean(value) => output.value(*value),
        Value::Integer(value) => output.value(*value),
        Value::Float(value) => output.value(*value),
        Value::Datetime(value) => write!(output, "{value}"),
        Value::Array(values) => {
            output.open_array()?;
            for (index, value) in values.iter().enumerate() {
                if index != 0 {
                    output.write_str(", ")?;
                }
                write_value(output, value)?;
            }
            output.close_array()
        }
        Value::Table(table) => {
            output.open_inline_table()?;
            for (index, (key, value)) in table.iter().enumerate() {
                if index != 0 {
                    output.write_str(", ")?;
                }
                write_key(output, key)?;
                output.write_str(" = ")?;
                write_value(output, value)?;
            }
            output.close_inline_table()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn random_tick_overrides_work_in_server_properties() {
        let path = Path::new("server.properties");
        let tree = parse_engine(
            path,
            &[
                (1, "engine.vanilla.random_ticks.enabled=false"),
                (2, "engine.vanilla.random_ticks.blocks=true"),
            ],
        )
        .unwrap();
        let config = decode(path, &tree).unwrap();
        assert_eq!(
            config.advanced.vanilla.random_ticks.sources(),
            (false, false)
        );
    }

    #[test]
    fn legacy_settings_round_trip_as_engine_properties() {
        let legacy = r#"
seed = "0"

[networking.management]
allowed_origins = ["https://example.com", "https://example.org"]

[plugins.overrides."locale.tools=봄"]
allow_unsigned = false
allowed_permissions = ["fs.read"]
environment = { "VALUE.KEY" = "  a\nb=#\"\\c  " }

[plugins.overrides.empty]

[[resource_pack.bedrock.packs]]
uuid = "00000000-0000-0000-0000-000000000001"
version = "1.0.0"
size = 123
download_url = "https://example.com/pack?version=1"

[unknown.example]
date = 2026-12-02T02:03:04Z
newline = "first\nsecond"
"#;
        let tree = parse_legacy(Path::new("sculith.toml"), legacy).unwrap();
        let encoded = render(&tree).unwrap();
        assert!(
            encoded.contains("engine.plugins.overrides.\"locale.tools=봄\".allow_unsigned=false")
        );
        assert!(encoded.contains("engine.plugins.overrides.empty={}"));
        assert!(encoded.contains(r#"engine.unknown.example.newline="first\nsecond""#));
        let lines: Vec<_> = encoded
            .lines()
            .enumerate()
            .map(|(index, line)| (index + 1, line))
            .collect();
        assert!(lines.iter().all(|(_, line)| line.starts_with(PREFIX)));
        let roundtrip = parse_engine(Path::new("server.properties"), &lines).unwrap();
        assert_eq!(roundtrip, tree);
        let config = decode(Path::new("server.properties"), &roundtrip).unwrap();
        assert_eq!(config.basic.seed.0, 0);
        assert_eq!(
            config.advanced.networking.management.allowed_origins.len(),
            2
        );
        let override_ = &config.advanced.plugins.overrides["locale.tools=봄"];
        assert_eq!(override_.allow_unsigned, Some(false));
        assert_eq!(override_.environment["VALUE.KEY"], "  a\nb=#\"\\c  ");
        assert_eq!(config.advanced.resource_pack.bedrock.packs[0].size, 123);
    }

    #[test]
    fn malformed_entries_report_original_line_and_do_not_expose_values() {
        let path = Path::new("server.properties");
        let lines = [
            (
                3,
                r#"engine.networking.management.secret="sensitive-secret""#,
            ),
            (9, "engine.networking.management.secret=false"),
        ];
        let error = parse_engine(path, &lines).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        let message = error.to_string();
        assert!(message.contains("server.properties:9:"));
        assert!(!message.contains("sensitive-secret"));

        for invalid in [
            "engine.[networking]",
            "engine.# secret=42",
            r#"engine.logging.file="""secret"#,
        ] {
            assert!(parse_engine(path, &[(8, invalid)]).is_err());
        }
    }

    #[test]
    fn typed_decode_rejects_invalid_values_without_substituting_defaults() {
        let path = Path::new("sculith.toml");
        let tree = parse_legacy(path, r#"networking.java.enabled="sensitive-secret""#).unwrap();
        let error = decode(path, &tree).err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(!error.to_string().contains("sensitive-secret"));
        assert!(parse_legacy(path, "networking.java.enabled =").is_err());
    }
}
