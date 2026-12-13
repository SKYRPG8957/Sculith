# Java version compatibility

Sculith's built-in Java listener uses **26.3 (777)**. Bedrock connects directly to Sculith on its own port.

## Java 26.4

For **26.4 (778)**, install Java 25, [Velocity 4.4.0 build 1](https://fill-data.papermc.io/v1/objects/4a0961a649e969fb900b34402d4433dc8dc6e76b17f3b0b8e6c6f984e421c7ea/velocity-4.4.0-1.jar) and [ViaVersion 5.13.0](https://github.com/ViaVersion/ViaVersion/releases/tag/5.13.0). Save the proxy as `velocity.jar` and put one ViaVersion JAR in its `plugins` folder. Follow the forwarding setup below and keep the backend protocol at **777**. Launch Sculith normally. The `--offline` launch option disables proxy forwarding.

Keep `online-mode = true` on Velocity. Build 45 of Velocity 4.3.1 rejects online-mode 26.4 logins before forwarding them. Both 26.3 and 26.4 received an authentication challenge on Velocity 4.4.0 build 1.

A separate local test used modern forwarding and two offline protocol clients, one per Java version. Both decoded the spawn location, 24 chunk sections, 46 inventory slots and a five-ingot update while Bedrock 2225 and 2259 were connected. Online account authentication and game rendering still need separate checks.

## Earlier Java clients

The earlier signed forwarding check used Velocity 4.3.1 build 45 and ViaVersion and ViaBackwards 5.12.3. Install Java 25, save the proxy JAR as `velocity.jar`, and put the translator JARs in Velocity's `plugins` directory. Add ViaRewind 4.2.0 for 1.7 and 1.8. [Velocity build 45](https://fill-data.papermc.io/v1/objects/0844bcabdcdb4f5b875906fd4c3365bc1bb76918e42bc595ed88ad195258dd75/velocity-4.3.1-45.jar) · [ViaVersion](https://github.com/ViaVersion/ViaVersion/releases/tag/5.12.3) · [ViaBackwards](https://github.com/ViaVersion/ViaBackwards/releases/tag/5.12.3) · [ViaRewind](https://github.com/ViaVersion/ViaRewind/releases/tag/4.2.0)

## Connect Velocity to Sculith

Run both processes on the same host. Put the Java address players use on Velocity, with Sculith's Java backend on a different loopback port. Choose a private, randomly generated forwarding secret. Save that secret as the only line in Velocity's `forwarding.secret` and use the same value in Sculith's `server.properties`.

Add or update these keys in `server.properties`.

```properties
java-enabled=true
java-ip=127.0.0.1
java-port=25566
engine.networking.proxy.enabled=true
engine.networking.proxy.velocity.enabled=true
engine.networking.proxy.velocity.secret="REPLACE_WITH_FORWARDING_SECRET"
```

Update the corresponding entries in the generated `velocity.toml`. This example binds the frontend to loopback for local testing. For a shared server, set `bind` to the Java address players will use and keep the Sculith backend on loopback.

```toml
bind = "127.0.0.1:25565"
online-mode = true
player-info-forwarding-mode = "MODERN"
forwarding-secret-file = "forwarding.secret"

[servers]
sculith = "127.0.0.1:25566"
try = ["sculith"]
```

Set the backend protocol in Velocity's `plugins/viaversion/config.yml`.

```yaml
velocity-servers:
  sculith: 777
```

Start Sculith from its server directory with `.\sculith.exe` in PowerShell or `./sculith` on Linux. Start Velocity with `java -jar velocity.jar`. Java connects to Velocity on port 25565. Bedrock uses the address and port in Sculith's Bedrock settings. [Velocity forwarding](https://docs.papermc.io/velocity/player-information-forwarding/)

## Shared form version floor

Use Java 1.21.6 or newer for native shared dialogs. To enforce that floor on a Velocity listener, add the following to `plugins/viaversion/config.yml`.

```yaml
block-versions: ["<1.21.6"]
```

Java 26.3 receives mapped dialog button sprites. The Bedrock client receives its authored UI layout through its own resource pack. [Shared forms and UI assets](resources.md#shared-forms)

## Java 1.7 connection settings

With ViaRewind 4.2.0, set `compression-threshold = -1` in the `[advanced]` section of `velocity.toml` for Java 1.7 clients. This disables packet compression on the Velocity listener. The ViaRewind development build `4.2.1-SNAPSHOT+395` includes a framing fix. Both 1.7 protocols also decoded spawn, terrain, and inventory with that build and Velocity's default compression settings. [ViaRewind framing issue](https://github.com/ViaVersion/ViaRewind/issues/616) · [Development build](https://hangar.papermc.io/ViaVersion/ViaRewind/versions/4.2.1-SNAPSHOT%2B395)

## Client capabilities

The signed forwarding checks on `0927c4fa6` decoded spawn, chunk data, and inventory on Java protocols 4 and 5 (1.7.2–1.7.10), 47 (1.8–1.8.9), 765 (1.20.3–1.20.4), 774 (1.21.11), 775 (26.1), 776 (26.2), and 777 (26.3). The tests also reached the world join packet on protocols 340 (1.12.2) and 393 (1.13). A direct Bedrock 2225 connection played alongside each Java version. The 1.7 and 1.8 checks used a platform at Y=65. Older clients with a fixed world height display terrain within their supported height range. [Sculith revision](https://github.com/SKYRPG8957/Sculith/tree/0927c4fa6ffead3244f7013ac41260fda86607fa)

Shared packs use a separate HTTP(S) origin for Java downloads through Velocity. Bedrock receives the native archive from Sculith. The generated Java archive targets 26.3. [Configure shared pack delivery](resources.md#shared-resources-with-velocity)
