//! The transferable subset of player queries. Never evaluate Bedrock scripts.
//! Unsupported terms invalidate the whole conjunction, including controller gates.

const MAX_TERMS: usize = 10;
const MAX_DEPTH: usize = 8;

#[derive(Clone, Default)]
pub(super) struct Condition(Vec<(&'static str, bool)>);

impl Condition {
    pub fn single(name: &'static str) -> Self {
        match name {
            "idle" => Self(vec![("moving", false)]),
            "airborne" => Self(vec![("grounded", false)]),
            "always" => Self::default(),
            _ => Self(vec![(name, true)]),
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        if value.len() > 256 || !value.is_ascii() {
            return None;
        }
        let lower = value.trim().trim_end_matches(';').to_ascii_lowercase();
        let mut tail = lower.as_str();
        let mut result = Self::default();
        let mut remaining = MAX_TERMS;
        result.group(&mut tail, false, 0, &mut remaining)?;
        tail.is_empty().then_some(result)
    }

    // Each exported layer is a single set of required and excluded flags.
    // A negated disjunction fits that format by excluding each term. A
    // positive disjunction cannot be expanded into layers without changing
    // playback when two alternatives are true at the same time.
    fn group(
        &mut self,
        tail: &mut &str,
        inverted: bool,
        depth: usize,
        remaining: &mut usize,
    ) -> Option<()> {
        if depth > MAX_DEPTH {
            return None;
        }
        loop {
            let input = tail.trim_start();
            let inner = input
                .strip_prefix('(')
                .map(|rest| (rest, inverted))
                .or_else(|| {
                    input
                        .strip_prefix('!')?
                        .trim_start()
                        .strip_prefix('(')
                        .map(|rest| (rest, !inverted))
                });
            if let Some((rest, negate)) = inner {
                *tail = rest;
                self.group(tail, negate, depth + 1, remaining)?;
                *tail = tail.strip_prefix(')')?;
            } else {
                *remaining = remaining.checked_sub(1)?;
                let end = input.find(['(', ')', '&', '|']).unwrap_or(input.len());
                let (atom, rest) = input.split_at(end);
                *tail = rest;
                let atom = atom.trim_end();
                if !matches!(
                    (inverted, atom),
                    (false, "1" | "1.0" | "true") | (true, "0" | "0.0" | "false")
                ) {
                    let (name, positive) = term(atom)?;
                    self.insert((name, positive != inverted))?;
                }
            }
            *tail = tail.trim_start();
            let Some(next) = tail.strip_prefix(if inverted { "||" } else { "&&" }) else {
                return Some(());
            };
            *tail = next;
        }
    }

    fn insert(&mut self, (name, positive): (&'static str, bool)) -> Option<()> {
        if let Some((_, prior)) = self.0.iter().find(|(other, _)| *other == name) {
            return (*prior == positive).then_some(());
        }
        self.0.push((name, positive));
        Some(())
    }

    pub fn and(&self, other: &Self) -> Option<Self> {
        let mut result = self.clone();
        for &item in &other.0 {
            result.insert(item)?;
        }
        Some(result)
    }

    pub fn inverse_of(&self, other: &Self) -> bool {
        matches!((self.0.as_slice(), other.0.as_slice()),
            ([(a, left)], [(b, right)]) if a == b && left != right)
    }

    pub fn simple(&self) -> Option<&'static str> {
        match self.0.as_slice() {
            [] => Some("always"),
            [(name, true)] => Some(name),
            [("moving", false)] => Some("idle"),
            [("grounded", false)] => Some("airborne"),
            _ => None,
        }
    }

    pub fn terms(&self, positive: bool) -> Vec<&'static str> {
        self.0
            .iter()
            .filter_map(|&(name, value)| (value == positive).then_some(name))
            .collect()
    }
}

fn term(value: &str) -> Option<(&'static str, bool)> {
    let (key, positive) = value
        .strip_prefix('!')
        .map_or((value, true), |rest| (rest.trim_start(), false));
    let key = key
        .strip_prefix("query.")
        .or_else(|| key.strip_prefix("q."))
        .unwrap_or(key);
    let (query, op, constant) = if let Some((name, rhs)) = key.split_once("==") {
        (name.trim_end(), "==", rhs.trim())
    } else if let Some((name, rhs)) = key.split_once("!=") {
        (name.trim_end(), "!=", rhs.trim())
    } else if let Some((name, rhs)) = key.split_once('>') {
        (name.trim_end(), ">", rhs.trim())
    } else {
        (key, "", "")
    };
    if matches!(query, "ground_speed" | "modified_move_speed") {
        return match (op, constant, positive) {
            (">", "0" | "0.0", true) => Some(("moving", true)),
            ("==", "0" | "0.0", true) => Some(("moving", false)),
            _ => None,
        };
    }
    let active = match (op, constant) {
        ("", "") | ("==", "1" | "1.0" | "true") | ("!=", "0" | "0.0" | "false") => positive,
        ("==", "0" | "0.0" | "false") | ("!=", "1" | "1.0" | "true") => !positive,
        _ => return None,
    };
    let name = match query {
        "is_moving" => "moving",
        "is_on_ground" => "grounded",
        "is_sprinting" => "sprinting",
        "is_sneaking" => "crouching",
        "is_swimming" => "swimming",
        "is_gliding" => "gliding",
        "is_sleeping" => "sleeping",
        "is_using_item" => "using",
        "is_riding" => "riding",
        _ => return None,
    };
    Some((name, active))
}

#[cfg(test)]
mod tests {
    use super::Condition;

    #[test]
    fn grouped_guards_preserve_every_required_and_excluded_query() -> Result<(), &'static str> {
        let gate = Condition::parse(
            " ( q.is_moving && (q.is_on_ground) ) && ! (q.is_sprinting || q.is_swimming); ",
        )
        .ok_or("missing grouped gate")?;
        assert_eq!(gate.terms(true), ["moving", "grounded"]);
        assert_eq!(gate.terms(false), ["sprinting", "swimming"]);
        let airborne =
            Condition::parse("!(query.is_on_ground == 1)").ok_or("missing negated comparison")?;
        assert_eq!(airborne.simple(), Some("airborne"));
        let moving = Condition::parse("!(!q.is_moving || false)").ok_or("failed to negate")?;
        assert_eq!(moving.simple(), Some("moving"));
        let nested = format!(
            "{}q.is_moving{}",
            "(".repeat(super::MAX_DEPTH),
            ")".repeat(super::MAX_DEPTH)
        );
        assert!(Condition::parse(&nested).is_some());
        assert!(Condition::parse(&format!("({nested})")).is_none());
        let repeated = ["q.is_moving"; 6].join(" && ");
        assert!(Condition::parse(&format!("({repeated}) && ({repeated})")).is_none());
        Ok(())
    }

    #[test]
    fn skip_the_whole_rule_outside_query_and_size_limits() {
        for expr in [
            "q.is_moving || q.is_sneaking",
            "(q.is_moving) || (q.is_sneaking)",
            "q.is_moving && (q.is_sprinting || q.is_swimming)",
            "!(q.is_moving && q.is_sneaking)",
            "!(q.is_sprinting || variable.unhandled)",
            "q.is_moving && !(q.is_moving || q.is_swimming)",
            "q.is_moving && ()",
            "(q.is_moving && q.is_sprinting",
            "q.is_moving) && (q.is_sprinting",
            "(q.is_moving) q.is_on_ground",
            "q.is_moving && (!q.is_sprinting); return true",
            "q.is_moving && ",
            "q.is_moving && q.is_ moving",
            "q.is_moving && !q.is_moving",
            "q.is_moving && q.ground_speed == 0",
            "q.is_on_ground && q.is_on_ground != true",
            "q.is_using_item && variable.unknown",
            "query.is_moving; return true",
            "q.ground_speed > 0.25",
        ] {
            assert!(Condition::parse(expr).is_none(), "{expr}");
        }
        let at_limit = ["q.is_moving"; 10].join(" && ");
        assert_eq!(
            Condition::parse(&at_limit).and_then(|c| c.simple()),
            Some("moving")
        );
        assert!(Condition::parse(&format!("{at_limit} && 1")).is_none());
        assert!(Condition::parse(&format!("{}q.is_moving", " ".repeat(256))).is_none());
    }

    #[test]
    fn canonical_negation_keeps_simple_triggers_and_detects_opposite_transitions()
    -> Result<(), &'static str> {
        let up = Condition::parse("!q.is_on_ground").ok_or("missing airborne")?;
        let down = Condition::parse("QUERY.IS_ON_GROUND != 0;").ok_or("missing grounded")?;
        assert!(up.inverse_of(&down));
        assert!(up.and(&down).is_none());
        assert_eq!(up.simple(), Some("airborne"));
        let mutating =
            Condition::parse("q.is_sneaking && q.is_on_ground").ok_or("missing conjunction")?;
        assert!(!up.inverse_of(&mutating));
        Ok(())
    }
}
