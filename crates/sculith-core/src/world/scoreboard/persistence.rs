use std::{
    borrow::Cow,
    fs::{self, File, Metadata},
    io::{self, Read, Write},
    path::Path,
};

use rustc_hash::FxHashMap;
use sculith_data::scoreboard::ScoreboardDisplaySlot;
use sculith_protocol::{NumberFormat, codec::var_int::VarInt, java::client::play::RenderType};
use sculith_util::text::{TextComponent, color::NamedColor, style::Style};
use sculith_world::chunk::io::write_file_atomically;
use serde::{Deserialize, Serialize};

use super::{
    CollisionRule, NameTagVisibility, Scoreboard, ScoreboardObjective, ScoreboardScore, Team,
};

const FILE_NAME: &str = ".sculith-scoreboard.json";
const VERSION: u32 = 1;
const MAX_FILE_BYTES: usize = 64 * 1024 * 1024;

pub fn read(dimension_folder: &Path) -> io::Result<Scoreboard> {
    let path = dimension_folder.join(FILE_NAME);
    read_file(&path).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("Failed to read {}: {error}", path.display()),
        )
    })
}

fn read_file(path: &Path) -> io::Result<Scoreboard> {
    let Some(metadata) = regular_file_metadata(path)? else {
        return Ok(Scoreboard::default());
    };
    if metadata.len() > MAX_FILE_BYTES as u64 {
        return Err(file_too_large());
    }

    let mut bytes = Vec::new();
    File::open(path)?
        .take(MAX_FILE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_FILE_BYTES {
        return Err(file_too_large());
    }
    let saved: StoredBoard<'_> = serde_json::from_slice(&bytes).map_err(invalid_data)?;
    saved.into_board()
}

pub fn write(dimension_folder: &Path, board: &Scoreboard) -> io::Result<()> {
    let path = dimension_folder.join(FILE_NAME);
    if regular_file_metadata(&path)?.is_none()
        && board.objectives.is_empty()
        && board.display_slots.is_empty()
        && board.scores.is_empty()
        && board.teams.is_empty()
    {
        return Ok(());
    }

    let saved = StoredBoard::from_board(board)?;
    let mut output = BoundedOutput::default();
    serde_json::to_writer(&mut output, &saved).map_err(invalid_data)?;

    let _ = regular_file_metadata(&path.with_extension("tmp"))?;
    write_file_atomically(&path, &output.0, true)
}

fn regular_file_metadata(path: &Path) -> io::Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(Some(metadata)),
        Ok(_) => Err(invalid_data("not a regular file")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn invalid_data(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

fn file_too_large() -> io::Error {
    invalid_data(format!("scoreboard exceeds {MAX_FILE_BYTES} bytes"))
}

#[derive(Default)]
struct BoundedOutput(Vec<u8>);

impl Write for BoundedOutput {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_FILE_BYTES - self.0.len() {
            return Err(file_too_large());
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredBoard<'a> {
    version: u32,
    objectives: Vec<StoredObjective<'a>>,
    scores: Vec<StoredScoreGroup<'a>>,
    display_slots: Vec<StoredSlot<'a>>,
    teams: Vec<StoredTeam<'a>>,
}

impl<'a> StoredBoard<'a> {
    fn from_board(board: &'a Scoreboard) -> io::Result<Self> {
        let mut objectives = Vec::with_capacity(board.objectives.len());
        for (name, objective) in &board.objectives {
            if name != &objective.name {
                return Err(invalid_data(format!(
                    "objective key {name:?} does not match its name"
                )));
            }
            objectives.push(StoredObjective {
                name: Cow::Borrowed(name),
                display_name: Cow::Borrowed(&objective.display_name),
                render_type: objective.render_type,
                number_format: objective
                    .number_format
                    .as_ref()
                    .map(StoredFormat::from_format),
                criterion: Cow::Borrowed(&objective.criterion),
            });
        }
        objectives.sort_unstable_by(|left, right| left.name.cmp(&right.name));

        let mut scores = Vec::with_capacity(board.scores.len());
        for (objective_name, objective_scores) in &board.scores {
            let mut rows = Vec::with_capacity(objective_scores.len());
            for (entity_name, score) in objective_scores {
                if entity_name != &score.entity_name || objective_name != &score.objective_name {
                    return Err(invalid_data(format!(
                        "score key {entity_name:?} in {objective_name:?} does not match its row"
                    )));
                }
                rows.push(StoredScore {
                    entity_name: Cow::Borrowed(entity_name),
                    value: score.value.0,
                    display_name: score.display_name.as_ref().map(Cow::Borrowed),
                    number_format: score.number_format.as_ref().map(StoredFormat::from_format),
                    locked: score.locked,
                });
            }
            rows.sort_unstable_by(|left, right| left.entity_name.cmp(&right.entity_name));
            scores.push(StoredScoreGroup {
                objective_name: Cow::Borrowed(objective_name),
                scores: rows,
            });
        }
        scores.sort_unstable_by(|left, right| left.objective_name.cmp(&right.objective_name));

        let mut display_slots: Vec<_> = board
            .display_slots
            .iter()
            .map(|(&slot, objective_name)| StoredSlot {
                slot,
                objective_name: Cow::Borrowed(objective_name),
            })
            .collect();
        display_slots.sort_unstable_by_key(|entry| entry.slot as u8);

        let mut teams = Vec::with_capacity(board.teams.len());
        for (name, team) in &board.teams {
            if name != &team.name {
                return Err(invalid_data(format!(
                    "team key {name:?} does not match its name"
                )));
            }
            teams.push(StoredTeam {
                name: Cow::Borrowed(name),
                display_name: Cow::Borrowed(&team.display_name),
                options: team.options,
                nametag_visibility: team.nametag_visibility,
                collision_rule: team.collision_rule,
                color: team.color,
                player_prefix: Cow::Borrowed(&team.player_prefix),
                player_suffix: Cow::Borrowed(&team.player_suffix),
                players: Cow::Borrowed(&team.players),
            });
        }
        teams.sort_unstable_by(|left, right| left.name.cmp(&right.name));

        Ok(Self {
            version: VERSION,
            objectives,
            scores,
            display_slots,
            teams,
        })
    }

    fn into_board(self) -> io::Result<Scoreboard> {
        if self.version != VERSION {
            return Err(invalid_data(format!(
                "unsupported scoreboard version {}",
                self.version
            )));
        }

        let mut board = Scoreboard::default();
        for objective in self.objectives {
            let name = objective.name.into_owned();
            let value = ScoreboardObjective::new(
                name.clone(),
                objective.display_name.into_owned(),
                objective.render_type,
                objective.number_format.map(StoredFormat::into_format),
                objective.criterion.into_owned(),
            );
            if board.objectives.insert(name.clone(), value).is_some() {
                return Err(invalid_data(format!(
                    "duplicate scoreboard objective {name:?}"
                )));
            }
        }

        for group in self.scores {
            let objective_name = group.objective_name.into_owned();
            let mut scores = FxHashMap::default();
            for score in group.scores {
                let entity_name = score.entity_name.into_owned();
                let value = ScoreboardScore {
                    entity_name: entity_name.clone(),
                    objective_name: objective_name.clone(),
                    value: VarInt(score.value),
                    display_name: score.display_name.map(Cow::into_owned),
                    number_format: score.number_format.map(StoredFormat::into_format),
                    locked: score.locked,
                };
                if scores.insert(entity_name.clone(), value).is_some() {
                    return Err(invalid_data(format!(
                        "duplicate scoreboard score {entity_name:?} in {objective_name:?}"
                    )));
                }
            }
            if board
                .scores
                .insert(objective_name.clone(), scores)
                .is_some()
            {
                return Err(invalid_data(format!(
                    "duplicate scoreboard score group {objective_name:?}"
                )));
            }
        }

        for entry in self.display_slots {
            if board
                .display_slots
                .insert(entry.slot, entry.objective_name.into_owned())
                .is_some()
            {
                return Err(invalid_data(format!(
                    "duplicate scoreboard display slot {:?}",
                    entry.slot
                )));
            }
        }

        for team in self.teams {
            let name = team.name.into_owned();
            let value = Team {
                name: name.clone(),
                display_name: team.display_name.into_owned(),
                options: team.options,
                nametag_visibility: team.nametag_visibility,
                collision_rule: team.collision_rule,
                color: team.color,
                player_prefix: team.player_prefix.into_owned(),
                player_suffix: team.player_suffix.into_owned(),
                players: team.players.into_owned(),
            };
            if board.insert_team_entry(name.clone(), value).is_some() {
                return Err(invalid_data(format!("duplicate scoreboard team {name:?}")));
            }
        }
        Ok(board)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredObjective<'a> {
    name: Cow<'a, str>,
    display_name: Cow<'a, TextComponent>,
    #[serde(with = "StoredRenderType")]
    render_type: RenderType,
    number_format: Option<StoredFormat<'a>>,
    criterion: Cow<'a, str>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredScoreGroup<'a> {
    objective_name: Cow<'a, str>,
    scores: Vec<StoredScore<'a>>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredScore<'a> {
    entity_name: Cow<'a, str>,
    value: i32,
    display_name: Option<Cow<'a, TextComponent>>,
    number_format: Option<StoredFormat<'a>>,
    locked: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredSlot<'a> {
    #[serde(with = "StoredDisplaySlot")]
    slot: ScoreboardDisplaySlot,
    objective_name: Cow<'a, str>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredTeam<'a> {
    name: Cow<'a, str>,
    display_name: Cow<'a, TextComponent>,
    options: i8,
    #[serde(with = "StoredNameTagVisibility")]
    nametag_visibility: NameTagVisibility,
    #[serde(with = "StoredCollisionRule")]
    collision_rule: CollisionRule,
    color: NamedColor,
    player_prefix: Cow<'a, TextComponent>,
    player_suffix: Cow<'a, TextComponent>,
    players: Cow<'a, [String]>,
}

#[derive(Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "value",
    rename_all = "snake_case",
    deny_unknown_fields
)]
enum StoredFormat<'a> {
    Blank,
    Styled(Cow<'a, Style>),
    Fixed(Cow<'a, TextComponent>),
}

impl<'a> StoredFormat<'a> {
    const fn from_format(format: &'a NumberFormat) -> Self {
        match format {
            NumberFormat::Blank => Self::Blank,
            NumberFormat::Styled(style) => Self::Styled(Cow::Borrowed(style)),
            NumberFormat::Fixed(text) => Self::Fixed(Cow::Borrowed(text)),
        }
    }

    fn into_format(self) -> NumberFormat {
        match self {
            Self::Blank => NumberFormat::Blank,
            Self::Styled(style) => NumberFormat::Styled(style.into_owned()),
            Self::Fixed(text) => NumberFormat::Fixed(text.into_owned()),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "RenderType", rename_all = "snake_case")]
enum StoredRenderType {
    Integer,
    Hearts,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "NameTagVisibility", rename_all = "camelCase")]
enum StoredNameTagVisibility {
    Always,
    Never,
    HideForOtherTeams,
    HideForOwnTeam,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "CollisionRule", rename_all = "camelCase")]
enum StoredCollisionRule {
    Always,
    Never,
    PushOtherTeams,
    PushOwnTeam,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "ScoreboardDisplaySlot", rename_all = "snake_case")]
enum StoredDisplaySlot {
    List,
    Sidebar,
    BelowName,
    #[serde(rename = "sidebar.team.black")]
    TeamBlack,
    #[serde(rename = "sidebar.team.dark_blue")]
    TeamDarkBlue,
    #[serde(rename = "sidebar.team.dark_green")]
    TeamDarkGreen,
    #[serde(rename = "sidebar.team.dark_aqua")]
    TeamDarkAqua,
    #[serde(rename = "sidebar.team.dark_red")]
    TeamDarkRed,
    #[serde(rename = "sidebar.team.dark_purple")]
    TeamDarkPurple,
    #[serde(rename = "sidebar.team.gold")]
    TeamGold,
    #[serde(rename = "sidebar.team.gray")]
    TeamGray,
    #[serde(rename = "sidebar.team.dark_gray")]
    TeamDarkGray,
    #[serde(rename = "sidebar.team.blue")]
    TeamBlue,
    #[serde(rename = "sidebar.team.green")]
    TeamGreen,
    #[serde(rename = "sidebar.team.aqua")]
    TeamAqua,
    #[serde(rename = "sidebar.team.red")]
    TeamRed,
    #[serde(rename = "sidebar.team.light_purple")]
    TeamLightPurple,
    #[serde(rename = "sidebar.team.yellow")]
    TeamYellow,
    #[serde(rename = "sidebar.team.white")]
    TeamWhite,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::world::scoreboard::NoTarget;
    use sculith_util::text::color::Color;

    #[test]
    fn board_round_trips_values_formats_slots_and_teams() -> io::Result<()> {
        let folder = tempfile::tempdir()?;
        let mut board = Scoreboard::new();
        board.add_objective(
            &NoTarget,
            ScoreboardObjective::new(
                "points",
                TextComponent::text("점수 😀").color(Color::Named(NamedColor::Gold)),
                RenderType::Hearts,
                Some(NumberFormat::Fixed(TextComponent::text("固定"))),
                "trigger",
            ),
        );
        let mut zero = ScoreboardScore::new(
            "#zero",
            "points",
            VarInt(0),
            Some(TextComponent::text("zero").bold()),
            Some(NumberFormat::Styled(Style {
                color: Some(Color::Named(NamedColor::Aqua)),
                bold: Some(true),
                italic: Some(false),
                ..Style::default()
            })),
        );
        zero.locked = false;
        board.update_score(&NoTarget, zero);
        board.update_score(
            &NoTarget,
            ScoreboardScore::new(
                "유니코드😀",
                "points",
                VarInt(-9),
                None,
                Some(NumberFormat::Blank),
            ),
        );
        board
            .scores
            .insert("empty group".to_owned(), FxHashMap::default());
        for slot in [
            ScoreboardDisplaySlot::List,
            ScoreboardDisplaySlot::BelowName,
            ScoreboardDisplaySlot::TeamDarkBlue,
        ] {
            board.set_display_objective(&NoTarget, slot, Some("points"));
        }
        board.add_team(
            &NoTarget,
            Team {
                name: "blue".to_owned(),
                display_name: TextComponent::text("파랑"),
                options: Team::ALLOW_FRIENDLY_FIRE,
                nametag_visibility: NameTagVisibility::HideForOtherTeams,
                collision_rule: CollisionRule::PushOwnTeam,
                color: NamedColor::DarkBlue,
                player_prefix: TextComponent::text("[B] ").color(Color::Named(NamedColor::Blue)),
                player_suffix: TextComponent::text("!"),
                players: vec!["유니코드😀".to_owned(), "#zero".to_owned()],
            },
        );

        write(folder.path(), &board)?;
        let restored = read(folder.path())?;
        assert_eq!(restored.get_score_value("#zero", "points"), Some(0));
        assert_eq!(restored.get_score_value("missing", "points"), None);
        assert_eq!(restored.objectives, board.objectives);
        assert_eq!(restored.scores, board.scores);
        assert_eq!(restored.display_slots, board.display_slots);
        assert!(restored.get_team("blue").is_some());

        let original_bytes = fs::read(folder.path().join(FILE_NAME))?;
        write(folder.path(), &restored)?;
        assert_eq!(original_bytes, fs::read(folder.path().join(FILE_NAME))?);
        Ok(())
    }

    #[test]
    fn only_existing_scoreboard_sidecars_are_replaced_with_empty_state() -> io::Result<()> {
        let folder = tempfile::tempdir()?;
        let vanilla_dir = folder.path().join("data/minecraft");
        fs::create_dir_all(&vanilla_dir)?;
        let vanilla = vanilla_dir.join("scoreboard.dat");
        fs::write(&vanilla, b"vanilla scoreboard contents")?;

        let board = read(folder.path())?;
        assert!(board.objectives.is_empty());
        assert!(board.scores.is_empty());
        assert!(board.teams.is_empty());
        assert!(board.display_slots.is_empty());
        write(folder.path(), &board)?;
        let sidecar = folder.path().join(FILE_NAME);
        assert!(!sidecar.try_exists()?);

        let mut populated = Scoreboard::new();
        populated.set_display_objective(&NoTarget, ScoreboardDisplaySlot::Sidebar, Some("points"));
        write(folder.path(), &populated)?;
        assert!(sidecar.try_exists()?);
        assert_eq!(
            read(folder.path())?.get_display_objective(ScoreboardDisplaySlot::Sidebar),
            Some("points")
        );
        write(folder.path(), &board)?;
        assert!(sidecar.try_exists()?);
        assert!(read(folder.path())?.display_slots.is_empty());
        assert_eq!(fs::read(vanilla)?, b"vanilla scoreboard contents");
        Ok(())
    }

    #[test]
    fn malformed_or_unsupported_sidecar_is_rejected_without_replacement() -> io::Result<()> {
        let folder = tempfile::tempdir()?;
        let path = folder.path().join(FILE_NAME);
        for bytes in [
            &b"{"[..],
            &br#"{"version":2,"objectives":[],"scores":[],"display_slots":[],"teams":[]}"#[..],
            &br#"{"version":1,"objectives":[],"scores":[],"display_slots":[{"slot":"sidebar","objective_name":"first"},{"slot":"sidebar","objective_name":"second"}],"teams":[]}"#[..],
        ] {
            fs::write(&path, bytes)?;
            assert!(read(folder.path()).is_err_and(|error| {
                error.kind() == io::ErrorKind::InvalidData
                    && error.to_string().contains(&path.display().to_string())
            }));
            assert_eq!(fs::read(&path)?, bytes);
        }
        File::create(&path)?.set_len(MAX_FILE_BYTES as u64 + 1)?;
        assert!(read(folder.path()).is_err_and(|error| error.kind() == io::ErrorKind::InvalidData));
        assert_eq!(fs::metadata(path)?.len(), MAX_FILE_BYTES as u64 + 1);
        Ok(())
    }
}
