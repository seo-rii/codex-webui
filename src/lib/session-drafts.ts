import type { SessionDraftPayload } from "./types";

type DraftOperation = () => Promise<SessionDraftPayload>;

// The page has one composer, but a slow write from a previous selection can
// still be in flight. Serialize writes only within the same profile + thread.
export class SessionDrafts {
  private text = "";
  private revision = 0;
  private pending: { timer: ReturnType<typeof setTimeout>; key: string; save: DraftOperation } | null = null;
  private writes = new Map<string, Promise<SessionDraftPayload>>();
  private onError: (key: string, error: unknown) => void;

  constructor(onError: (key: string, error: unknown) => void) {
    this.onError = onError;
  }

  // Selection resets and restored text are not user edits.
  reset(text = "") {
    this.revision++;
    this.text = text;
    if (this.pending) clearTimeout(this.pending.timer);
    this.pending = null;
  }

  edit(key: string, text: string, save: DraftOperation) {
    if (text === this.text) return;
    this.reset(text);
    this.pending = { key, save, timer: setTimeout(() => this.flush(), 260) };
  }

  flush(keyToWaitFor?: string) {
    if (!this.pending) return keyToWaitFor ? this.writes.get(keyToWaitFor) : undefined;
    const { key, save, timer } = this.pending;
    clearTimeout(timer);
    this.pending = null;
    const result = this.write(key, save);
    void result.catch(error => this.onError(key, error));
    return result;
  }

  write(key: string, save: DraftOperation) {
    const previous = this.writes.get(key);
    const result = previous ? previous.then(save, save) : save();
    this.writes.set(key, result);
    const done = () => {
      if (this.writes.get(key) === result) this.writes.delete(key);
    };
    void result.then(done, done);
    return result;
  }

  // Begin with the detail request and validate again when both have arrived.
  // Typing and then deleting text also invalidates an older read.
  read(key: string, load: DraftOperation) {
    if (this.pending?.key === key) return null;
    const revision = ++this.revision;
    const previous = this.writes.get(key);
    const saved = (previous ?? load()).catch(error => {
      if (this.revision === revision) this.onError(key, error);
      return null;
    });
    return { saved, current: () => this.revision === revision };
  }
}
