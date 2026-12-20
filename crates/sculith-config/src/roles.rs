use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;

use serde::{Deserialize, Serialize};
use std::sync::Arc;
use uuid::Uuid;

use crate::networking::NetworkingConfig;

/// Startup policy stays outside the live server structs shared with native plugins.
#[derive(Default, Deserialize, Serialize)]
#[serde(transparent)]
pub struct Roles(
    /// Roles indexed by their operator-defined name.
    pub BTreeMap<String, CommandRole>,
);

/// A group of authenticated logins with the same startup permissions.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CommandRole {
    /// Login UUIDs, independent of the current player save.
    pub members: Vec<Uuid>,
    /// Exact permission nodes to grant.
    #[serde(default)]
    pub allow: Vec<String>,
    /// Exact permission nodes to revoke, including grants from other roles.
    #[serde(default)]
    pub deny: Vec<String>,
}

fn valid_node(node: &str) -> bool {
    let part = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
    };
    node.split_once(':')
        .is_some_and(|(namespace, key)| namespace.split('.').all(part) && key.split('.').all(part))
}

impl Roles {
    /// Roles belong to login identities, never to display names or linked save IDs.
    pub fn validate(&self, net: &NetworkingConfig) -> io::Result<()> {
        if self.0.is_empty() {
            return Ok(());
        }
        let java = &net.java;
        let bedrock = &net.bedrock;
        if net.proxy.enabled
            || (java.enabled
                && !(java.online_mode && java.encryption && java.authentication.enabled))
            || (bedrock.enabled && !(bedrock.online_mode && bedrock.authentication.enabled))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "engine.roles requires direct authenticated logins on each enabled listener",
            ));
        }
        for (name, role) in &self.0 {
            if name.is_empty()
                || !name
                    .chars()
                    .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-'))
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid name in engine.roles",
                ));
            }
            let invalid = |why: &str| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("engine.roles.{name}: {why}"),
                )
            };
            let mut members = HashSet::new();
            if role.members.is_empty()
                || role
                    .members
                    .iter()
                    .any(|id| id.is_nil() || !members.insert(*id))
            {
                return Err(invalid("expected distinct, non-nil login UUIDs"));
            }
            let mut rules = HashSet::new();
            for node in role.allow.iter().chain(&role.deny) {
                if !valid_node(node) || !rules.insert(node) {
                    return Err(invalid(
                        "expected distinct exact permission nodes, e.g. sculith:command.tps",
                    ));
                }
            }
            if rules.is_empty() {
                return Err(invalid("set allow or deny"));
            }
        }
        Ok(())
    }

    /// Resolve group membership before opening listeners. Share the rules for
    /// a group rather than duplicating every rule for every member.
    pub fn compile(&self, net: &NetworkingConfig) -> io::Result<RoleIndex> {
        self.validate(net)?;
        let mut index = RoleIndex::default();
        for role in self.0.values() {
            let rules: Arc<Rules> = Arc::new(
                role.allow
                    .iter()
                    .map(|key| (key.clone(), true))
                    .chain(role.deny.iter().map(|key| (key.clone(), false)))
                    .collect(),
            );
            for id in &role.members {
                index
                    .members
                    .entry(*id)
                    .or_default()
                    .push(Arc::clone(&rules));
            }
        }
        Ok(index)
    }
}

type Rules = HashMap<String, bool>;

/// Read-only defaults for authenticated player permission checks.
#[derive(Default)]
pub struct RoleIndex {
    members: HashMap<Uuid, Vec<Arc<Rules>>>,
}

impl RoleIndex {
    /// Match only the specified node. A denial wins over any other group's grant.
    #[must_use]
    pub fn decision(&self, id: &Uuid, node: &str) -> Option<bool> {
        let mut result = None;
        for rule in self.members.get(id)? {
            match rule.get(node) {
                Some(false) => return Some(false),
                Some(true) => result = Some(true),
                None => {}
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn denies_win_without_sharing_other_permissions_or_operator_status()
    -> Result<(), Box<dyn std::error::Error>> {
        let [staff, helper, guest] = [1, 2, 3].map(Uuid::from_u128);
        let tps = "sculith:command.tps";
        let ban = "minecraft:command.ban";
        let roles = Roles(BTreeMap::from([
            (
                "block".into(),
                CommandRole {
                    members: vec![helper],
                    allow: vec![],
                    deny: vec![ban.into()],
                },
            ),
            (
                "staff".into(),
                CommandRole {
                    members: vec![staff, helper],
                    allow: vec![tps.into(), ban.into()],
                    deny: vec![],
                },
            ),
        ]));
        let index = roles.compile(&NetworkingConfig::default())?;
        assert_eq!(index.decision(&helper, tps), Some(true));
        assert_eq!(index.decision(&helper, "sculith:command.tps.extra"), None);
        assert_eq!(index.decision(&guest, tps), None);
        assert_eq!(index.decision(&helper, ban), Some(false));
        assert_eq!(index.decision(&staff, ban), Some(true));
        Ok(())
    }
}
