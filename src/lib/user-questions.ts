import type { CodexItem, PendingServerRequest } from "./types";

type Choice = { label: string; description: string };
export type QuestionDraft = { choice?: string; text?: string };
export type UserQuestion = {
  id: string;
  alias?: string;
  replayId?: string;
  title: string;
  header: string;
  secret: boolean;
  choices: Choice[];
};

type Reply = { questionItemId: string; question: string; answer: string };
const start = "<send_user_message_question_reply>";
const end = "</send_user_message_question_reply>";

export function isNonBlockingInput(request: Pick<PendingServerRequest, "method" | "params">) {
  return request.method === "item/tool/requestUserInput" &&
    (request.params.isBlocking ?? request.params.is_blocking) === false;
}

export function inputQuestions(request: PendingServerRequest): UserQuestion[] {
  if (!Array.isArray(request.params.questions)) return [];
  return request.params.questions.flatMap((q) => {
    if (!q || typeof q.id !== "string" || typeof q.question !== "string") return [];
    const choices: Choice[] = [];
    for (const option of Array.isArray(q.options) ? q.options : []) {
      if (typeof option?.label !== "string" || !option.label.trim()) continue;
      choices.push({ label: option.label, description: typeof option.description === "string" ? option.description : "" });
    }
    return [{
      id: q.id, title: q.question, header: typeof q.header === "string" ? q.header : "",
      secret: (q.isSecret ?? q.is_secret) === true, choices
    }];
  });
}

export function inputResponse(answers: Record<string, string> | null) {
  return {
    answers: Object.fromEntries(Object.entries(answers ?? {}).map(([id, text]) => [id, { answers: [text] }]))
  };
}

const encoder = new TextEncoder();
function asyncQuestionId(id: string, index: number) {
  return JSON.stringify(["request_user_input_async", id, index]);
}

export function asyncQuestions(item: CodexItem): UserQuestion[] {
  if (!Array.isArray(item.questions)) return [];
  return item.questions.flatMap((q, index) => {
    if (!q || typeof q.title !== "string" || !q.title.trim()) return [];
    const choices: Choice[] = [];
    for (const option of Array.isArray(q.options) ? q.options.slice(0, 32) : []) {
      if (typeof option === "string" && option.trim() && option.length <= 512 && encoder.encode(option).length <= 512) {
        choices.push({ label: option, description: "" });
      }
    }
    return [{
      id: asyncQuestionId(item.id, index),
      alias: typeof item.asyncMessageAlias === "string" ? asyncQuestionId(item.asyncMessageAlias, index) : undefined,
      // A server-provided rollout ID can match a reply from another tab.
      // Only a locally replaced row (alias) should affect the mounted draft.
      replayId: typeof item.asyncReplayId === "string" ? asyncQuestionId(item.asyncReplayId, index) : undefined,
      title: q.title, header: "", secret: false, choices
    }];
  });
}

export function isQuestionAnswered(answered: ReadonlySet<string> | null, item: CodexItem, question: UserQuestion) {
  return Boolean(answered && (answered.has(question.id) || answered.has(item.id) ||
    (question.alias && answered.has(question.alias)) ||
    (question.replayId && answered.has(question.replayId)) ||
    (typeof item.asyncReplayId === "string" && answered.has(item.asyncReplayId)) ||
    (typeof item.asyncMessageAlias === "string" && answered.has(item.asyncMessageAlias))));
}

// Match Codex Desktop and TUI's answer identity and 512-byte question prefix.
// Keep the user's full text, including newlines, inside a JSON string.
export function asyncQuestionReply(question: UserQuestion, answer: string) {
  const prefix = new Uint8Array(512);
  const { written } = encoder.encodeInto(question.title, prefix);
  const title = new TextDecoder().decode(prefix.subarray(0, written)).replace(/[\r\n]/g, " ");
  const body: Reply[] = [{ questionItemId: question.id, question: title, answer: answer.trim() }];
  return `${start}\n${JSON.stringify(body)}\n${end}`;
}

export function parseQuestionReply(text: string): Reply[] | null {
  let value = text.trim();
  if (value.startsWith("# Context from my IDE setup:\n")) {
    const marker = "\n## My request for Codex:\n";
    const boundary = value.lastIndexOf(marker);
    if (boundary < 0) return null;
    value = value.slice(boundary + marker.length).trim();
  }
  if (!value.startsWith(start) || !value.endsWith(end)) return null;
  try {
    const parsed = JSON.parse(value.slice(start.length, -end.length));
    const replies = Array.isArray(parsed) ? parsed : [parsed];
    if (replies.length && replies.every(reply => typeof reply?.questionItemId === "string" &&
        typeof reply.question === "string" && typeof reply.answer === "string")) return replies;
  } catch {
    // A malformed or quoted envelope is ordinary user text.
  }
  return null;
}

export function displayQuestionReply(text: string) {
  return parseQuestionReply(text)?.map(({ question, answer }) =>
    `> ${question.replace(/\n/g, "\n> ")}\n\n${answer}`
  ).join("\n\n") ?? text;
}

// Track only IDs touched during each read. Replacing a delayed snapshot's
// whole pending list would drop unrelated requests recovered on reconnect.
export class PendingRequestReads {
  private reads = new Set<{ scope: string; changedIds: Set<string> }>();
  private requests = new WeakMap<Promise<unknown>, { scope: string; changedIds: Set<string>; order: number }>();
  private issued = 0;
  private applied = 0;

  // Call only after checking the selected profile, thread and selection
  // generation. An unsuccessful newer request never supersedes an older one.
  accept(order: number) {
    if (order <= this.applied) return false;
    this.applied = order;
    return true;
  }

  changed(scope: string, id: string) {
    if (!id) return;
    for (const read of this.reads) if (read.scope === scope) read.changedIds.add(id);
  }

  async track<T>(scope: string, request: Promise<T>) {
    // The transport coalesces identical GETs. A second caller must inherit
    // the original read's edits and position, including changes before it joined.
    const read = this.requests.get(request) ?? { scope, changedIds: new Set<string>(), order: ++this.issued };
    this.requests.set(request, read);
    this.reads.add(read);
    try {
      return { payload: await request, changedIds: read.changedIds, order: read.order };
    } finally {
      this.reads.delete(read);
    }
  }
}

export function reconcilePendingRequests(
  incoming: PendingServerRequest[],
  current: PendingServerRequest[],
  changedIds?: ReadonlySet<string>
) {
  if (!changedIds?.size) return incoming;
  return [
    ...incoming.filter(request => !changedIds.has(request.id)),
    ...current.filter(request => changedIds.has(request.id))
  ];
}
