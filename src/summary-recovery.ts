export function singleFlightByKey<K, V, A = undefined>(
  operation: (key: K, context?: A) => Promise<V>,
): (key: K, context?: A) => Promise<V> {
  const pending = new Map<K, Promise<V>>();
  return (key, context) => {
    const inFlight = pending.get(key);
    if (inFlight) return inFlight;

    const task = Promise.resolve().then(() => operation(key, context));
    pending.set(key, task);
    const clear = () => {
      if (pending.get(key) === task) pending.delete(key);
    };
    task.then(clear, clear);
    return task;
  };
}

type MissingSummaryRecoveryOptions<TIdea> = {
  requestIdeaId: string;
  selectedIdeaId: () => string | undefined;
  alreadyRecovered: boolean;
  run: (ideaId: string) => Promise<void>;
  recover: (ideaId: string) => Promise<TIdea | null>;
  getIdeaId: (idea: TIdea) => string;
};

export type MissingSummaryRecoveryResult<TIdea> =
  | { kind: 'completed' }
  | { kind: 'recovered'; idea: TIdea }
  | { kind: 'selection-changed'; idea: TIdea }
  | { kind: 'recovery-failed'; error: unknown; recoveryError?: unknown }
  | { kind: 'failed'; error: unknown };

export async function runWithMissingSummaryRecovery<TIdea>(
  options: MissingSummaryRecoveryOptions<TIdea>,
): Promise<MissingSummaryRecoveryResult<TIdea>> {
  try {
    await options.run(options.requestIdeaId);
    return { kind: 'completed' };
  } catch (error) {
    if (!shouldRecoverMissingSummaryTarget(
      error,
      options.requestIdeaId,
      options.selectedIdeaId(),
      options.alreadyRecovered,
    )) {
      return { kind: 'failed', error };
    }

    let idea: TIdea | null;
    try {
      idea = await options.recover(options.requestIdeaId);
    } catch (recoveryError) {
      return { kind: 'recovery-failed', error, recoveryError };
    }
    if (!idea) return { kind: 'recovery-failed', error };

    const recoveredIdeaId = options.getIdeaId(idea);
    if (options.selectedIdeaId() !== recoveredIdeaId) {
      return { kind: 'selection-changed', idea };
    }

    try {
      await options.run(recoveredIdeaId);
      return { kind: 'recovered', idea };
    } catch (retryError) {
      return { kind: 'failed', error: retryError };
    }
  }
}

export function saveRetryTarget(
  requestIdeaId: string,
  selectedIdeaId: string | undefined,
  editGenerationChanged: boolean,
  recoveredIdeaId?: string,
): string | undefined {
  if (recoveredIdeaId && selectedIdeaId === recoveredIdeaId) return recoveredIdeaId;
  if (selectedIdeaId === requestIdeaId && editGenerationChanged) return requestIdeaId;
  return undefined;
}

export function shouldRecoverMissingSummaryTarget(
  error: unknown,
  requestIdeaId: string,
  selectedIdeaId: string | undefined,
  alreadyRecovered: boolean,
): boolean {
  const message = String(error).toLowerCase();
  return !alreadyRecovered
    && requestIdeaId.length > 0
    && requestIdeaId === selectedIdeaId
    && message.includes('idea not found');
}
