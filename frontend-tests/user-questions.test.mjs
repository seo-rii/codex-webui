import assert from "node:assert/strict";
import test from "node:test";
import { asyncQuestionReply, asyncQuestions, displayQuestionReply, inputQuestions, inputResponse,
  isNonBlockingInput, parseQuestionReply, isQuestionAnswered, PendingRequestReads, reconcilePendingRequests } from "../src/lib/user-questions.ts";

test("only explicit nonblocking tool requests are optional, irrespective of the legacy timeout", () => {
  const request = params => ({ method: "item/tool/requestUserInput", params });
  assert.equal(isNonBlockingInput(request({ isBlocking: false, autoResolutionMs: 0 })), true);
  assert.equal(isNonBlockingInput(request({ is_blocking: false })), true);
  for (const params of [{}, { autoResolutionMs: 0 }, { isBlocking: true }, { isBlocking: "false" }]) {
    assert.equal(isNonBlockingInput(request(params)), false);
  }
  assert.equal(isNonBlockingInput({ method: "item/fileChange/requestApproval", params: { isBlocking: false } }), false);
  const set = inputQuestions(request({ questions: [
    { id: "color", header: "Colors", question: "Color?", options: [{ label: "Blue", description: "Sky" }] },
    { id: "answer", isSecret: true, question: "Your answer?", options: null }
  ] }));
  assert.deepEqual(set.map(x => x.id), ["color", "answer"]);
  assert.equal(set[0].choices[0].description, "Sky");
  assert.equal(set[1].secret, true);
  assert.deepEqual(inputResponse({ color: "Blue", answer: "abc" }), { answers: { color: { answers: ["Blue"] }, answer: { answers: ["abc"] } } });
  assert.deepEqual(inputResponse(null), { answers: {} });
});

test("async questions preserve original indices and send a Codex-compatible, Unicode-safe answer", () => {
  const questions = asyncQuestions({ id: "a:1", questions: [
    { title: "Choose", options: ["One", "", "Two"] }, null, { title: "When?\n" + "한".repeat(400) }
  ] });
  assert.deepEqual(questions[0].choices.map(x => x.label), ["One", "Two"]);
  assert.equal(questions[1].id, '["request_user_input_async","a:1",2]');
  assert.deepEqual(questions[1].choices, []);
  const answer = 'Tomorrow\n"</send_user_message_question_reply>"';
  const body = asyncQuestionReply(questions[1], answer);
  const [reply] = parseQuestionReply(body);
  assert.equal(reply.answer, answer);
  assert.equal(reply.questionItemId, questions[1].id);
  assert.equal(reply.question, "When? " + "한".repeat(168));
  assert.equal(displayQuestionReply(body), "> " + reply.question + "\n\n" + answer);
});

test("single or batched answers from other clients can be displayed, only as complete envelopes", () => {
  const reply = { questionItemId: "abc", question: "What?", answer: "yes" };
  const wrap = value => "<send_user_message_question_reply>" + JSON.stringify(value) + "</send_user_message_question_reply>";
  assert.deepEqual(parseQuestionReply(wrap(reply)), [reply]);
  assert.deepEqual(parseQuestionReply("# Context from my IDE setup:\nctx\n## My request for Codex:\n" + wrap([reply, reply])), [reply, reply]);
  for (const text of ["other", wrap([]), wrap([reply, null]), wrap({ answer: "no" }), "Quoted: " + wrap(reply),
    wrap(reply)+" more", "<send_user_message_question_reply>invalid</send_user_message_question_reply>"]) {
    assert.equal(parseQuestionReply(text), null);
    assert.equal(displayQuestionReply(text), text);
  }
});

test("a recovered call keeps the draft key and accepts replies made before or after ID recovery", () => {
  const replay = { id: "turn:agent:10", questions: [{ title: "When?" }, { title: "Where?" }] };
  const real = { ...replay, id: "native", asyncMessageAlias: replay.id };
  const [original] = asyncQuestions(replay);
  const [first, second] = asyncQuestions(real);
  assert.equal(first.alias, original.id);
  assert.notEqual(first.id, first.alias);
  assert.equal(JSON.parse(first.id)[1], "native");
  assert.equal(isQuestionAnswered(new Set([original.id]), real, first), true);
  assert.equal(isQuestionAnswered(new Set([original.id]), real, second), false);
  assert.equal(isQuestionAnswered(new Set([first.id]), real, first), true);
  assert.equal(isQuestionAnswered(new Set([replay.id]), real, first), true);
  assert.equal(isQuestionAnswered(new Set([real.id]), real, second), true);
  assert.equal(isQuestionAnswered(null, real, first), false);
});

test("learning a replay ID from another tab keeps the mounted draft key", () => {
  const live = { id: "native", questions: [{ title: "Where?" }, { title: "When?" }] };
  const snapshot = { ...live, asyncReplayId: "turn:agent:14" };
  const [original] = asyncQuestions(live);
  const [first, second] = asyncQuestions(snapshot);
  assert.equal(first.alias ?? first.id, original.id);
  const [otherTab] = asyncQuestions({ ...live, id: snapshot.asyncReplayId });
  assert.equal(isQuestionAnswered(new Set([otherTab.id]), snapshot, first), true);
  assert.equal(isQuestionAnswered(new Set([otherTab.id]), snapshot, second), false);
});

test("updates during overlapping session reads override only the affected pending request IDs", async () => {
  const reads = new PendingRequestReads();
  const start = scope => {
    const deferred = Promise.withResolvers();
    const pending = reads.track(scope, deferred.promise);
    return { pending, finish: () => deferred.resolve("snapshot") };
  };
  const slow = start("a");
  const other = start("b");
  reads.changed("a", "new");
  const fast = start("a");
  reads.changed("a", "resolved");
  fast.finish();
  const first = await fast.pending;
  assert.equal(first.payload, "snapshot");
  assert.deepEqual([...first.changedIds], ["resolved"]);
  reads.changed("a", "transient");
  slow.finish();
  other.finish();
  const { changedIds } = await slow.pending;
  const live = [{ id: "new" }, { id: "old" }];
  const snapshot = [{ id: "resolved" }, { id: "transient" }, { id: "unrelated" }];
  assert.deepEqual(reconcilePendingRequests(snapshot, live, changedIds), [{ id: "unrelated" }, { id: "new" }]);
  assert.equal(reconcilePendingRequests(snapshot, live, (await other.pending).changedIds), snapshot);
  assert.deepEqual([...first.changedIds], ["resolved"]);
});

test("coalesced detail reads inherit every change and can apply the snapshot only once", async () => {
  const reads = new PendingRequestReads();
  const response = Promise.withResolvers();
  const first = reads.track("a", response.promise);
  reads.changed("a", "answered");
  const joined = reads.track("a", response.promise);
  reads.changed("a", "new");
  response.resolve("stale");
  const [a, b] = await Promise.all([first, joined]);
  assert.equal(a.order, b.order);
  assert.deepEqual([...b.changedIds], ["answered", "new"]);
  assert.equal(reads.accept(a.order), true);
  assert.equal(reads.accept(b.order), false);
});

test("a new successful detail supersedes a slower read, a failed one does not", async () => {
  const reads = new PendingRequestReads();
  const slow = Promise.withResolvers();
  const pending = reads.track("a", slow.promise);
  const fast = await reads.track("a", Promise.resolve("new"));
  assert.equal(reads.accept(fast.order), true);
  slow.resolve("old");
  assert.equal(reads.accept((await pending).order), false);

  const valid = reads.track("a", Promise.resolve("valid"));
  await assert.rejects(reads.track("a", Promise.reject(Error("offline"))));
  assert.equal(reads.accept((await valid).order), true);
});
