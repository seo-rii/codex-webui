import type { CodexItem, PendingServerRequest } from "./types";

type Choice = { label: string; description: string };
export type UserQuestion = {
  id: string;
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

export function asyncQuestions(item: CodexItem): UserQuestion[] {
  if (!Array.isArray(item.questions)) return [];
  return item.questions.flatMap((q, index) => {
    if (!q || typeof q.title !== "string" || !q.title.trim()) return [];
    const choices: Choice[] = [];
    for (const option of Array.isArray(q.options) ? q.options.slice(0, 32) : []) {
      if (typeof option === "string" && option.trim() && option.length <= 512) {
        choices.push({ label: option, description: "" });
      }
    }
    return [{
      id: JSON.stringify(["request_user_input_async", item.id, index]),
      title: q.title, header: "", secret: false, choices
    }];
  });
}

// Match Codex Desktop and TUI's answer identity and 512-byte question prefix.
// Keep the user's full text, including newlines, inside a JSON string.
export function asyncQuestionReply(question: UserQuestion, answer: string) {
  const encoder = new TextEncoder();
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
