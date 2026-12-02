/** One way to answer a block: an option of the sbx approval, or sand's own. */
export type Choice = { id: string; label: string; isDeny: boolean }

/**
 * A host the sandbox could not reach, or a host directory the agent asked to
 * mount (`mount`, its path in `host`). `approval` is the sbx approval id when
 * the daemon published one; without it, allowing adds a rule for this sandbox.
 */
export type Block = {
  id: string
  host: string
  approval?: string
  choices: Choice[]
  /** `failed`: sand could not do it (no dialog on the host, say), and `message` says why and what to run there. */
  status: 'open' | 'sent' | 'failed'
  message?: string
  /** A deny rule blocks it, which allowing lifts for this sandbox. */
  isRuled?: boolean
  /** A mount the agent asked for, with its words on why. */
  mount?: { reason?: string }
}

/**
 * A question sand asks in this UI instead of a Tern card, one whose answer
 * gives the agent nothing (whether to update to a newer image), never access.
 */
export type Question = { id: string; question: string; yes: string; no: string; status: 'open' | 'sent' }

declare module 'claude-code' {
  interface PluginState {
    'sand': { blocks: Shaped<Block[]>; question: Shaped<Question | null> }
  }
}
