# Packet events

`PacketReceivedEvent` and `PacketSentEvent` expose play packets on both editions
through their ID and raw payload. For decoded Bedrock packets the Wasm event
also exposes named fields under `packet`. Blocking handlers can replace the ID
and raw payload or
cancel delivery. Outgoing edits now apply to current clients as well as clients
admitted by a protocol translator. An unchanged result retains the original
encoded buffer. Injected packets are not echoed back to current-client observers.

## When sent packet callbacks run

The server sends packets while it holds locks that a callback may need. It
therefore puts a packet that a handler wants to see into a queue of its
connection, and the callbacks run after the code that sent the packet has moved
on. Packets to the same player that follow wait behind it, whether a handler
wants them or not, so the client receives everything in the order in which it
was sent. To undo an action, cancel the event of that action and not its packet.

Maps, the recipe book, teleports and the packets that spawn a Bedrock player
depend on the result of their callbacks. Here the server waits for the packets
ahead and runs the callbacks at once. Terrain depends on it as well, but takes
its turn in the queue while the game goes on. A packet that a callback sends to
the same player goes out before the packet of the event. It has callbacks of its
own. After three packets in a row that were sent this way, the next one goes out
without callbacks, so that handlers cannot answer each other forever.

A player who is disconnected receives the disconnect packet next, and the
packets that still wait are dropped.

A crowd of players produces most packets, because everybody gets each step of
everybody else. The server measures how fast plugins handle them. Once they need
longer than a tick for the packets that wait, the players take turns: viewers get
only the latest position of a player, less often but still about once a second,
and the game keeps its speed. They also get no velocity for players who bump into
each other, only for knockback. If plugins still need more than a second for what
waits, ticks pause, each time for a second at most. The server log names plugins
that are behind in more than four seconds of a minute.

## Choosing packet types

A handler that looks at every packet costs a plugin call for each of them, and a
player gets hundreds per second. Name the packet types a handler needs, and all
others skip it:

- Wasm v0.1: `Context::register_packet_event_handler` with `PacketTypes`, in WIT
  `register-packet-event`
- Native Rust: `Context::register_packet_event` with `PacketNames`

Java packets use their vanilla names, such as `system_chat`, and the server finds
the right ID for each client version. Bedrock packets use the names in
`assets/bedrock/packets.json`, such as `Text`. A handler gets no packets of an
edition without names. Registration fails for a name that no packet has. Wasm
v0.2 has no such function yet.

## Received packets

Nonblocking Bedrock receive handlers observe packet snapshots after blocking
filters have finished. Each connection delivers these snapshots in order in a
bounded queue. The input path keeps processing while observers wait. A full
queue, a closed or moved session, or a change of registered handlers can discard
waiting notifications. Blocking handlers apply cancellation and replacement
before the world processes the packet.

## Outgoing edits

Native handlers and the experimental Wasm v0.2 host also support extra outgoing
packets. These are queued after the original, or on their own when it is cancelled.
Stable Wasm v0.1 retains its existing record and supports ID, payload and
cancellation changes without a component ABI change.

A Bedrock filter that cancels `LevelChunk` can supply a replacement in the
same event. For native protocols the replacement must identify the same
dimension and chunk coordinates. Unrelated extras still go out. An empty
result leaves the column unconfirmed, so filtered terrain cannot complete
the player's initial spawn. A cancelled dimension acknowledgement or
`PlayerSpawn` also remains pending until a later attempt succeeds.

A handler may query chunk readiness while observing a spawn or view update.
If it teleports the player, the server rechecks the destination before
queuing the prepared terrain. Cancelling Java's center chunk batch start
suppresses the rest of that batch.

Bedrock scoreboard packets pass through the play event in display order. The
per-connection queue runs filters outside the scoreboard locks and lets
ordinary packets flow while the filter waits. A world or personal board change
discards pending updates from the old display and sends its cleanup before
publishing the new board. The same queue serves registered protocol translators.

The Bedrock decoder checks that the current protocol codec consumes the complete
packet body. Code generation uses existing packet readers and the field layout
of supported `PacketWrite` derives. It projects nested records, lists,
variants and NBT into the Wasm packet types. Movement input flags expose two
64-bit words, with the lower word first. Unsigned fields represented by signed
WIT integers preserve their wire bits.

Wasm v0.1 projects fields and variants represented by its existing interface.
Wasm v0.2 also includes typed fields in Bedrock connection events and covers
shared packet types such as chat and animation in both directions. A payload
without a compatible decoder or variant is reported as `Unknown`. The typed
fields describe the payload passed to the callback. Returning edits uses the
packet ID and raw payload fields.

The server negotiates a Bedrock version for each connection. On the outbound
path, packet observers receive the common representation before the server
encodes the final frame. For 2259 the encoder adds the network recovery profile,
transfer option, sound options and queue flag on parameterized text. Rust
plugins receive `V_1_26_70` for both 1.26.70 and 1.26.71, which share protocol
2259. The existing Wasm version enums report `Unknown` for this family.
Wasm v0.2 plugins can call `get-protocol-version` on the Bedrock client to
distinguish 2259 from 2225. See [client compatibility](compatibility.md).

Under protocol 2225, v0.2 has decoders for all 37 serverbound and 78
clientbound packet IDs defined by Sculith. For pre-encoded assets the observed
packet uses a payload record, such as `c-biome-definition-list-payload` or
`c-crafting-data-payload`, with the decoded contents. The protocol catalogue
also lists packet IDs for which Sculith has no codec.

## Bedrock packet IDs

Bedrock packet definitions use generated constants from
`assets/bedrock/packets.json`, pinned to gophertunnel's protocol 2225 catalogue.
The name lookup includes retained legacy IDs. Names describe known wire IDs;
they do not indicate gameplay or typed decoder coverage. Known packets without
a gameplay handler still reach raw packet observers and are logged at debug level.

The catalogue corrected seven stale IDs: both stonecutter directions,
matchmaking state and cancellation, signed audio registration and playback,
and block passengers. Signed audio now includes the fourth registration string
and trailing playback options; matchmaking options use the two optional fields
in protocol 2225. Neither matchmaking nor signed audio services are implemented
by these codecs.

The public packet records changed in ABI 10. Rebuild native plugins against
the same revision as the server. The experimental v0.2 packet records are
regenerated with the codecs.

The experimental v0.2 clientbound packet variant includes
`c-start-item-cooldown` with the Bedrock category and remaining ticks.
Rebuild v0.2 components that use these typed packet records against the new WIT.

`ActorPickRequest` (35) uses a fixed signed little-endian 64-bit entity ID.
Creative players can now pick a nearby tracked mob to create or select its
mapped spawn egg. It shares the block-pick inventory selection and updates.
Unknown IDs, IDs outside the engine's entity ID range, and distant targets are
ignored. Entity data copying and targets without a spawn egg remain unsupported.
The experimental v0.2 typed packet view includes this request; native Rust and
stable v0.1 observers retain their raw packet interfaces and existing ABI.

## Pick selection events

Block and mob picks now use one inventory operation for both editions, following
the native first-empty-hotbar policy. If a pick would change the selected slot,
`PlayerItemHeldEvent` fires before changing items or selection. Cancellation
leaves the inventory unchanged and resynchronizes the client.

Callbacks run without an inventory guard. The operation checks its plan and
selected slot again before committing so callback changes are retained.
The native fixture checks cancellation, callback reads and inventory
mutation with independent Java and Bedrock clients.

## Creative inventory requests

The server checks the player's game mode and every creative catalogue ID before
applying any action in that request. Only Creative mode can create items this
way. IDs start at 1; 0 and IDs beyond the advertised catalogue are rejected.
The creative repetition byte does not multiply the result: a creation supplies
one stack at the item's normal limit. Other crafting requests retain their own
repetition handling.

Both editions use `InventoryCreativeEvent` before writing the inventory.
Native creation requests first calculate player-slot, cursor and drop changes.
Each changed player slot uses its Java player-screen index in the event;
native cursor changes and outside-inventory drops use `-1`. If any event is
cancelled, the request applies none of its planned changes or drops.

Callbacks run without screen or inventory guards. Before applying changes, the
server checks the affected stacks, screen, world and game mode again. Plugin
changes are retained if a plan becomes stale. Inventory and cursor corrections
follow rejected native requests; Java also sends the actual slot after a veto
or callback mutation. Equipment notifications and world drops run after unlocking.
Native creation supports the player's inventory, equipment and cursor. Recipe
and container-specific operations continue through their specialized handlers;
mixing those operations into a creative creation request is rejected.

## Player inventory requests

Native take, place, swap, drop and destroy requests against player-owned slots
and the cursor use the same snapshot and commit checks as creative creation.
Counts, matching components, stack limits, slot permissions and game mode are
validated before any changes. A later invalid action also rejects preceding
swaps and world drops. A legal transfer from a slot to itself changes nothing.
Spectators cannot move stacks; only Creative mode can destroy them. Standalone
consume requests need a crafting context and are rejected on this path.

Ordinary requests fire the existing `InventoryInteractEvent`. Planned drops,
including creative-output drops, fire `PlayerDropItemEvent` before the commit.
Callbacks can read the screen and inventory without retaining their locks;
cancellation leaves the plan unapplied and callback changes are retained.
Actual inventory, cursor and equipment follow both successful and rejected
requests. Recipes and specialized screens retain their separate handlers.

Planned ordinary UI requests first fire `InventoryClickEvent`, then the general
interaction event. A click veto skips the interaction event and leaves the plan
unapplied. The click carries the original cursor and the first physical slot
touched by the request, using current screen indices. Cursor-only operations use
the outside slot `-999` and no clicked item. Bedrock requests do not identify a
mouse button, so their click type is `Unknown` and hotbar button is `-1`.
Legacy hotbar drops have no UI click event; creative creation retains its
`InventoryCreativeEvent` path. Specialized container clicks use their
screen-specific handlers.

Creative destruction also fires `InventoryCreativeEvent` after the click and
interaction callbacks, once per affected target with its final planned stack.
Slot numbers use the player's canonical inventory layout; the cursor uses `-1`.
An empty result reports air with count zero. A veto leaves preceding moves and
destruction unapplied; callback changes survive stale-plan rejection.

## Cursor drags

Bedrock's `ServerboundCursorItemDrag` packet marks the current world and screen
until the client sends stop or the screen changes. A validated request
distributing cursor items to slots in the player inventory or a generic storage
window fires `InventoryDragEvent` after click and interaction callbacks.

Cancellation rejects the whole stack request and resends the actual slots and
cursor. Callbacks can read or edit the inventory before commit. An edit to a
planned stack invalidates that plan and survives the rejection.

Native plugins use ABI 13 for the client layout change. Wasm plugins retain the
existing `InventoryDragEvent` record.

## Manual crafting

Manual Bedrock requests for recipes that consume their ingredients in the
player or crafting-table grid use a single inventory plan. The shared recipe
matcher supplies the output. The request must consume the planned input counts
and distribute the result before the plan can commit.

After click and interaction callbacks, the server fires `CraftItemEvent` and
`PrepareItemCraftEvent`. Both receive the output item identifier, matching the
existing Java event payload. Each callback can veto the craft. The server
rechecks the grid, destination and active screen before applying the changes.
It sends the actual grid, main inventory and cursor after either result.

## Storage requests

Ordinary stack requests in a generic storage screen use the same plan. The
server binds the packet to its open screen and world, validates storage indices
and the rest of the request, then runs the click, interaction and drop
callbacks before applying changes. A veto or an invalid later action leaves
the request unapplied. The response corrects the active storage window along
with the player's inventory and cursor, including changes made by callbacks.

When the chunk unloads, the scheduler saves the current block entity data with
that chunk. On reload, the next viewer receives the saved contents.

The world processes player input queues in order before ticking players. Java
and Bedrock requests that touch the same storage see the effects of earlier
requests in that tick. Frozen ticks use the same input order. The input queues
preserve each player's packet order and per-tick limit.

## Item use events

Both editions dispatch `PlayerInteractEvent` before preparing timed item use or
swapping equipment. Cancellation skips those effects and the item-use callback.
The handler also rechecks the used stack, selected slot, game mode and world
after callbacks; a changed snapshot rejects the old action and corrects the
owner from current inventory and health. It does not clear use state written by
a callback. Java retains its consume and fishing callbacks before interaction.

These checks cover native click-air and Java use-item handlers. Native block and
entity interaction handlers retain their separate paths.

## Inventory close

Closing returns the cursor stack through the shared screen handler. The native
close reply then uses the same owner inventory synchronization as stack requests,
including the actual cursor in UI window `124`. It captures inventory, cursor
and equipment after close callbacks, so callback-written stacks are not replaced
with an assumed empty cursor.

## Legacy inventory transactions

Legacy slot groups request synchronization. The server returns the actual slots
without moving or dropping their contents. Queries allow two groups with two
slots each. Invalid containers or indices reject the transaction and resynchronize
the owner.

Normal transactions accept a verified main-inventory/world drop pair. The old
stack, remaining stack and dropped type/count must agree with the server's
snapshot. The existing inventory plan runs interaction and drop callbacks before
applying changes; only a copy of the server stack enters the world.

Item-use, entity-use and release journals describe client predictions and are
never applied as inventory writes. The declared hotbar and held type, aux value
and count are checked against the server; client NBT and runtime state do not
replace server data. Selection changes honor `PlayerItemHeldEvent` and recheck
the stack, world and game mode after callbacks. Nearby rejected block predictions
are corrected from the world, while air use does not read the supplied block
position.

Offhand air use and release are supported. Offhand block/entity transactions and
the legacy item-use break subtype are rejected; native breaking continues through
`PlayerAction` and input-carried block actions. Modern stack network-ID prediction
journals and specialized container transactions remain separate work.

## Entity tracking callbacks

Tracking releases its entity-map and viewer-list locks before sending packets
or calling player filters. A packet observer may remove an entity during spawn
or motion delivery without waiting on the tracker that invoked it. The pending
spawn or motion can still be cancelled through `PacketSentEvent`. Removed
entities are checked before pairing and non-player updates.
The native ABI and Wasm interfaces are unchanged.

## Before player creation

Native Rust plugins can subscribe to `JavaConnectionPacketReceivedEvent`,
`JavaConnectionPacketSentEvent`, `BedrockConnectionPacketReceivedEvent` and
`BedrockConnectionPacketSentEvent`. The experimental v0.2 component API exposes
these events too; its host remains disabled by default. Stable v0.1 components
do not have connection-event variants.

Java events identify the connection, version and handshake/status/login/config
state. Bedrock events identify the connection and negotiated protocol, which is
zero before the first network-settings request is admitted. Incoming payloads
are in the client's format; outgoing payloads are in the server's format.
Once a Bedrock player exists, its packets use the player packet events.

The initial Bedrock network-settings request now reaches the connection event
before version admission, and current clients' login traffic uses the same hooks.
Default version admission still applies to packets a handler leaves unchanged.

## Interop Fixtures

See the [Wasm fixture](../tests/interop/plugin/README.md) and
[native fixture](../tests/interop/connections/README.md) for cross-edition packet
hook and connection-event integration tests. Typed packet views and Bedrock
gameplay decoders cover a subset of the protocol; raw events always retain the
unconverted payloads.
