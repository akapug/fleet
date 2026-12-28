declare module 'claude-code' {
  interface PluginState {
    /** When each skill was last opened, and the last two compactions, in milliseconds: written and read by hooks/register.ts. */
    'fleet-carry': { skills: { opened: Record<string, number>; compacted: [previous: number, last: number] } }
  }
}
