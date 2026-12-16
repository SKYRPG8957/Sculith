//! Compare a released Wasm guest contract with the candidate host's WIT.
use std::{env, path::Path};

use anyhow::{Context, Result, bail, ensure};
use wit_component::{
    ComponentEncoder, StringEncoding, dummy_module, embed_component_metadata, targets,
};
use wit_parser::{ManglingAndAbi, PackageId, Resolve, WorldId};

const SUPPORTED: [(&str, &str); 2] = [
    ("v0.1", "sculith:plugin@0.1.0"),
    ("v0.2", "sculith:plugin@0.2.0"),
];

struct Contract {
    resolve: Resolve,
    package: PackageId,
    world: WorldId,
}

impl Contract {
    fn new(resolve: Resolve, package: PackageId) -> Result<Self> {
        let world = resolve.select_world(&[package], Some("plugin"))?;
        Ok(Self {
            resolve,
            package,
            world,
        })
    }

    fn from_directory(path: &Path) -> Result<Self> {
        let mut resolve = Resolve::default();
        let (package, _) = resolve.push_dir(path)?;
        Self::new(resolve, package)
    }

    fn check_compatible_host(&self, candidate: &Self) -> Result<()> {
        ensure!(
            self.resolve.packages[self.package].name
                == candidate.resolve.packages[candidate.package].name,
            "the published WIT package identity or version changed"
        );

        // The old guest component gets its imports and exports entirely from
        // the released WIT. No arbitrary guest code runs in this check.
        let mut guest = dummy_module(&self.resolve, self.world, ManglingAndAbi::Standard32);
        embed_component_metadata(
            &mut guest,
            &self.resolve,
            self.world,
            StringEncoding::UTF8,
            false,
        )?;
        let guest = ComponentEncoder::default()
            .module(&guest)?
            .validate(true)
            .encode()?;
        targets(&candidate.resolve, candidate.world, &guest, false).context(
            "a guest compiled against the published WIT does not match the candidate host contract",
        )
    }
}

fn main() -> Result<()> {
    let mut args = env::args_os().skip(1);
    let (Some(released), Some(candidate), None) = (args.next(), args.next(), args.next()) else {
        bail!(
            "usage: sculith-plugin-abi-check <released-plugin-wit-dir> <candidate-plugin-wit-dir>"
        );
    };
    for (directory, expected_id) in SUPPORTED {
        let released = Contract::from_directory(&Path::new(&released).join(directory))?;
        let candidate = Contract::from_directory(&Path::new(&candidate).join(directory))?;
        ensure!(
            released.resolve.packages[released.package].name.to_string() == expected_id,
            "{directory}: the released fixture package must be {expected_id}"
        );
        released
            .check_compatible_host(&candidate)
            .with_context(|| format!("checking {expected_id}"))?;
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;

    const PUBLISHED: &str = "
        package example:plugin@0.1.0;
        world plugin {
            import log: func(message: string);
            export on-load: func(count: u32);
        }
    ";

    fn compile(source: &str) -> anyhow::Result<Contract> {
        let mut resolve = wit_parser::Resolve::default();
        let package = resolve.push_str("plugin.wit", source)?;
        Contract::new(resolve, package)
    }

    #[test]
    fn published_guest_accepts_same_contract() -> anyhow::Result<()> {
        let baseline = compile(PUBLISHED)?;
        let candidate = compile(PUBLISHED)?;
        baseline.check_compatible_host(&candidate)
    }

    #[test]
    fn old_guest_rejects_changed_lifecycle_signature() -> anyhow::Result<()> {
        let baseline = compile(PUBLISHED)?;
        let candidate = compile(&PUBLISHED.replace("count: u32", "count: string"))?;
        assert!(baseline.check_compatible_host(&candidate).is_err());
        Ok(())
    }

    #[test]
    fn old_guest_rejects_renamed_package_even_with_matching_shapes() -> anyhow::Result<()> {
        let baseline = compile(PUBLISHED)?;
        let candidate = compile(&PUBLISHED.replace("example:plugin", "example:other"))?;
        assert!(baseline.check_compatible_host(&candidate).is_err());
        Ok(())
    }

    #[test]
    fn old_guest_accepts_documentation_changes() -> anyhow::Result<()> {
        let baseline = compile(PUBLISHED)?;
        let candidate = compile(&PUBLISHED.replace(
            "export on-load",
            "/// Descriptive only.\n            export on-load",
        ))?;
        baseline.check_compatible_host(&candidate)
    }
}
