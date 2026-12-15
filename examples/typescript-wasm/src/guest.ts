import type { Context } from 'sculith:plugin/context@0.1.0';
import type { Event } from 'sculith:plugin/event@0.1.0';
import type { Server } from 'sculith:plugin/server@0.1.0';
import type {
  CommandSender,
  CommandSuggestions,
  ConsumedArgs,
  SuggestionRequest,
} from 'sculith:plugin/command@0.1.0';
import type { ChunkBuffer, Entity, GenerationPhase } from 'sculith:plugin/world@0.1.0';
import { TextComponent } from 'sculith:plugin/text@0.1.0';

const JOIN_HANDLER = 1;

export const metadata = {
  getMetadata() {
    return {
      name: 'welcome-ts',
      version: '0.1.0',
      authors: ['Sculith example contributors'],
      description: 'Greets players using the stable Sculith WIT host API.',
      dependencies: [],
      permissions: [],
    };
  },
};

export function initPlugin(): void {}

export function onLoad(context: Context): void {
  // A short synchronous handler can inspect the cancellation flag before sending.
  context.registerEvent(JOIN_HANDLER, 'player-join-event', 'lowest', true);
}

export function onUnload(_context: Context): void {}

export function handleEvent(id: number, _server: Server, event: Event): Event {
  if (id === JOIN_HANDLER && event.tag === 'player-join-event' && !event.val.cancelled) {
    const player = event.val.player;
    player.sendSystemMessage(TextComponent.text(`Welcome to Sculith, ${player.getName()}!`), false);
  }
  return event;
}

// The stable world exports these hooks even if the plugin never registers them.
// Do not keep borrowed host handles or enable any background work here.
export function handleCommand(
  _id: number,
  _sender: CommandSender,
  _server: Server,
  _args: ConsumedArgs,
): number {
  return 0;
}

export function handleCommandSuggestion(
  _id: number,
  _sender: CommandSender,
  _server: Server,
  request: SuggestionRequest,
): CommandSuggestions {
  return { start: request.start, length: 0, values: [] };
}

export function handleTask(_id: number, _server: Server): void {}
export function handleIpcMessage(_sender: string, _message: Uint8Array): Uint8Array {
  return new Uint8Array();
}
export function handleAiGoalCanStart(_id: number, _server: Server, _entity: Entity): boolean {
  return false;
}
export function handleAiGoalShouldContinue(_id: number, _server: Server, _entity: Entity): boolean {
  return false;
}
export function handleAiGoalStart(_id: number, _server: Server, _entity: Entity): void {}
export function handleAiGoalTick(_id: number, _server: Server, _entity: Entity): void {}
export function handleAiGoalStop(_id: number, _server: Server, _entity: Entity): void {}
export function handleGeneratePhase(_id: number, _phase: GenerationPhase, _chunk: ChunkBuffer): void {}
