import assert from "node:assert/strict";
import test from "node:test";
import { SessionDrafts } from "../src/lib/session-drafts.ts";

const unexpected = () => assert.fail("unexpected request");

test("hydration and unchanged composer modes never cause an empty clear or a redundant save", () => {
  const drafts = new SessionDrafts(unexpected);
  drafts.edit("a", "", unexpected);
  drafts.reset("Saved text");
  drafts.edit("a", "Saved text", unexpected);
  drafts.flush();
});

test("a late read cannot restore erased text or replace an edit waiting to be saved", async () => {
  const writes = [];
  const drafts = new SessionDrafts(unexpected);
  const read = drafts.read("a", async () => ({ draft: "older" }));
  drafts.edit("a", "typed", unexpected);
  drafts.edit("a", "", async () => writes.push("cleared"));
  assert.equal((await read.saved).draft, "older");
  assert.equal(read.current(), false);
  assert.equal(drafts.read("a", unexpected), null);
  drafts.flush();
  assert.deepEqual(writes, ["cleared"]);
});

test("a quick switch back follows the newest write without another read, and profiles save independently", async () => {
  const drafts = new SessionDrafts(unexpected);
  const first = Promise.withResolvers();
  const writes = [];
  const submit = (key, text, result) => {
    drafts.edit(key, text, async () => {
      writes.push(text);
      return result ?? { draft: text };
    });
    drafts.flush();
  };
  submit("a:1", "first", first.promise);
  submit("a:1", "second");
  drafts.reset();
  submit("b:1", "independent");
  drafts.reset();
  const read = drafts.read("a:1", unexpected);
  assert.deepEqual(writes, ["first", "independent"]);
  first.resolve({ draft: "first" });
  assert.equal((await read.saved).draft, "second");
  assert.deepEqual(writes, ["first", "independent", "second"]);
  assert.equal(read.current(), true);
  drafts.reset();
  assert.equal(read.current(), false);
});

test("a rejected save does not prevent later saves and failed reads do not clear the draft", async () => {
  const errors = [];
  const drafts = new SessionDrafts((key, error) => errors.push([key, error.message]));
  const fail = async () => { throw new Error("offline"); };
  drafts.edit("a", "unsaved", fail);
  drafts.flush();
  await drafts.write("a", async () => ({ draft: "edited" }));
  assert.equal(await drafts.read("a", fail).saved, null);
  assert.deepEqual(errors, [["a", "offline"], ["a", "offline"]]);
});
