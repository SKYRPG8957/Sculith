# Third-Party Assets & Attribution Notice

This repository contains data files, protocol mappings, and game assets necessary for Minecraft protocol compatibility, server emulation, and world generation.

---

### 1. Minecraft Assets & Data Packs
* **Java interoperability**: The generated Java protocol tables in `crates/sculith-data/src/generated/java_*.rs` include network registry and tag data from Java 26.3 and 26.4. See [regeneration instructions](../docs/java-version-compatibility.md#rebuilding-the-protocol-tables).
* **Files**: `assets/blocks.json`, `assets/items.json`, `assets/entities.json`, `assets/fluids.json`, `assets/properties.json`, `assets/en_us_java.json`, and `assets/java/` (26.4 protocol and registry IDs from the official server reports).
* **Copyright**: © Mojang Studios / Microsoft Corporation.
* **Terms**: These files are extracted or derived from Minecraft client and server releases. They are provided solely for compatibility, server emulation, and interoperability under the terms of the [Minecraft End User License Agreement (EULA)](https://www.minecraft.net/en-us/eula) and [Mojang Brand and Assets Guidelines](https://www.minecraft.net/en-us/usage-guidelines).
* **Note**: The build and code generator download vanilla data packs and structures directly from Mojang's official release servers on demand. Mojang Studios owns these files, which are governed by the asset terms above.

---

### 2. Bedrock & Geyser Mappings
* Bedrock 1.26.70 item and block data are adapted from [CloudburstMC/Data](https://github.com/CloudburstMC/Data/tree/1e0c2ffd2b6dc5f3c246dc2bd95733d5e06a75e3). Modifications include server-assigned IDs, creative entries, state ordering and fallback mappings. See [Apache License 2.0](bedrock/LICENSE-CLOUDBURST).
* **Files**: `assets/bedrock/`
* **Copyright**: © 2019-2026 GeyserMC (https://geysermc.org) and contributors.
* **License**: MIT License (see `assets/bedrock/LICENSE-GEYSER`).
* **Bedrock Dedicated Server (BDS) Data**: Portions of Bedrock state metadata are mined from BDS under standard Minecraft usage guidelines.


---

### 4. Conventional Tags (`c:`)
* **Files**: `assets/conventional_tags/data/c/tags/`
* **Standard**: Fabric & NeoForge Conventional / Common Tags specification.
* **License**: Apache-2.0 / MIT.

---

### 5. Sculith Source Code and Plugin SDK
* **Server source** uses GPL-3.0. [License](../LICENSE) · [Source attribution](../UPSTREAM.md)
* **Plugin SDK** crates use MIT OR Apache-2.0. [Rust API](../crates/sculith-plugin-api/Cargo.toml) · [WIT](../crates/sculith-plugin-wit/Cargo.toml) · [Utilities](../crates/sculith-plugin-utils/Cargo.toml)
