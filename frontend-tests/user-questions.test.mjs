import assert from "node:assert/strict";
import test from "node:test";
import { asyncQuestionReply, asyncQuestions, displayQuestionReply, inputQuestions, inputResponse,
  isNonBlockingInput, parseQuestionReply } from "../src/lib/user-questions.ts";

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
