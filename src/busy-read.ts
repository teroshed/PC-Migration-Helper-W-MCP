// A read refused because the database is busy (the running inventory holds the write lock) is
// retried a few times with short delays; if it still fails, the owner reads a plain sentence
// instead of the raw database text (pure apart from the injected wait, unit tested).

export const BUSY_RETRY_DELAYS_MS = [150, 400, 900] as const;
export const BUSY_FOLDER_READ = 'Still reading this folder while the scan is busy. Try again.';
export const BUSY_DETAILS_READ = 'Still reading this item while the scan is busy. Try again.';
export const BUSY_REVIEW_READ = 'Still reading the review while the scan is busy. Try again.';

export function isBusyRead(cause: unknown): boolean {
  const text = cause instanceof Error ? cause.message : String(cause);
  return /database (table )?is locked|database is busy|SQLITE_BUSY|SQLITE_LOCKED/i.test(text);
}

const wait = (ms: number) => new Promise<void>(resolve => setTimeout(resolve, ms));

export async function retryBusyRead<T>(read: () => Promise<T>, message: string,
  delays: readonly number[] = BUSY_RETRY_DELAYS_MS, pause: (ms: number) => Promise<void> = wait): Promise<T> {
  for (let attempt = 0; ; attempt += 1) {
    try {
      return await read();
    } catch (cause) {
      if (!isBusyRead(cause)) throw cause;
      const delay = delays[attempt];
      if (delay === undefined) throw new Error(message);
      await pause(delay);
    }
  }
}
