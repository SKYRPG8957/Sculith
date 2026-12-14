//! Reduce stateless controllers to the same predicates as direct player scripts.
//! Only a single state or two states with inverse transitions can be flattened.

use std::{collections::BTreeMap, path::Path};

use anyhow::{Result, ensure};
use serde_json::Value;

use super::{AnimationReport, player};
use crate::{MAX_JSON_BYTES, bedrock_json};

type Rules = Vec<(String, &'static str)>;

#[derive(Default)]
pub(super) struct Controllers(BTreeMap<String, Option<Rules>>);

impl Controllers {
    pub(super) fn read(root: &Path, report: &mut AnimationReport) -> Result<Self> {
        let mut controllers = Self::default();
        let mut bytes = 0;
        for file in player::files(root, "animation_controllers")? {
            bytes += file.metadata()?.len();
            ensure!(
                bytes <= 32 * MAX_JSON_BYTES,
                "controller JSON exceeds 32 MiB"
            );
            let Ok(document) = bedrock_json::read::<Value>(&file) else {
                report.skip(
                    &file.strip_prefix(root)?.to_string_lossy(),
                    "invalid controller JSON",
                );
                continue;
            };
            if let Some(entries) = document["animation_controllers"].as_object() {
                for (id, controller) in entries {
                    if id.len() > 192 || !id.starts_with("controller.animation.") {
                        continue;
                    }
                    ensure!(controllers.0.len() < 512, "too many animation controllers");
                    controllers
                        .0
                        .entry(id.clone())
                        .and_modify(|existing| *existing = None)
                        .or_insert_with(|| flatten(controller));
                }
            }
        }
        Ok(controllers)
    }

    pub(super) fn bindings(&self, id: &str) -> Option<&[(String, &'static str)]> {
        self.0.get(id)?.as_deref()
    }
}

fn transition<'a>(state: &'a Value, target: &str) -> Option<&'a str> {
    let [rule] = state["transitions"].as_array()?.as_slice() else {
        return None;
    };
    let test = rule.as_object()?;
    if test.len() != 1 {
        return None;
    }
    test.get(target)?.as_str()
}

fn append(out: &mut Rules, state: &Value, trigger: &'static str) -> Option<()> {
    if state
        .as_object()?
        .keys()
        .any(|key| !matches!(key.as_str(), "animations" | "transitions"))
    {
        return None;
    }
    let Some(actions) = state.get("animations") else {
        return Some(());
    };
    for action in actions.as_array()? {
        let (alias, condition) = player::action(action)?;
        let condition = condition?;
        let rule = match (trigger, condition) {
            ("always", other) | (other, "always") => other,
            (left, right) if left == right => left,
            _ => return None,
        };
        if alias.len() > 192 || out.len() >= 64 || out.iter().any(|(name, _)| name == alias) {
            return None;
        }
        out.push((alias.to_owned(), rule));
    }
    Some(())
}

fn flatten(controller: &Value) -> Option<Rules> {
    let states = controller["states"].as_object()?;
    let start = controller
        .get("initial_state")
        .map_or(Some("default"), Value::as_str)?;
    let initial = states.get(start)?;
    let mut rules = Vec::new();
    match states.len() {
        1 if initial.get("transitions").is_none() => append(&mut rules, initial, "always")?,
        2 => {
            let (other, next) = states.iter().find(|(key, _)| key.as_str() != start)?;
            let enter = player::condition(transition(initial, other)?)?;
            let leave = player::condition(transition(next, start)?)?;
            if !matches!(
                (enter, leave),
                ("moving", "idle")
                    | ("idle", "moving")
                    | ("grounded", "airborne")
                    | ("airborne", "grounded")
            ) {
                return None;
            }
            append(&mut rules, initial, leave)?;
            append(&mut rules, next, enter)?;
        }
        _ => return None,
    }
    (!rules.is_empty()).then_some(rules)
}
