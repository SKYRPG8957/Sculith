// Check the whole export surface against the generated guest world, not a copied ABI.
type ImplementsWorld<T extends typeof import('sculith:plugin/plugin@0.1.0')> = T;
export type CheckedWelcomeGuest = ImplementsWorld<typeof import('./guest.js')>;
