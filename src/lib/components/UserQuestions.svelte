<script lang="ts">
  import { Check, MessageCircleQuestion, Send } from "lucide-svelte";
  import { SvelteMap } from "svelte/reactivity";
  import { localeSignal } from "$lib/i18n";
  import { m } from "$lib/paraglide/messages.js";
  import type { QuestionDraft, UserQuestion } from "$lib/user-questions";

  let {
    questions,
    optional = false,
    suggestFirst = false,
    readOnly = false,
    resolution = null,
    draft,
    ondraft,
    busy,
    onrespond
  }: {
    questions: UserQuestion[];
    optional?: boolean;
    suggestFirst?: boolean;
    readOnly?: boolean;
    resolution?: "answered" | "skipped" | null;
    draft?: Record<string, QuestionDraft>;
    ondraft: (draft: Record<string, QuestionDraft>) => void;
    busy: boolean;
    onrespond: (answers: Record<string, string> | null) => Promise<boolean>;
  } = $props();

  // Regular drafts survive virtualized rows and session changes. Passwords
  // should never leave the mounted form until the user submits them.
  const privateFields = new SvelteMap<string, QuestionDraft>();
  const open = $derived(!readOnly && !resolution);
  const ui = $derived.by(() => {
    const _locale = $localeSignal;
    return {
      heading: optional ? m.async_question() : m.input_required(),
      hint: m.async_question_hint(),
      placeholder: m.type_your_response(),
      skip: m.question_skip(),
      submit: optional ? m.question_send_answer() : m.submit_response(),
      answered: m.question_answered(),
      skipped: m.question_skipped()
    };
  });

  function field(question: UserQuestion): QuestionDraft {
    const key = question.alias ?? question.id;
    const value = question.secret ? privateFields.get(key) : draft && Object.hasOwn(draft, key) ? draft[key] : undefined;
    return value ?? { choice: suggestFirst ? question.choices[0]?.label : undefined };
  }

  function setField(question: UserQuestion, value: QuestionDraft) {
    const key = question.alias ?? question.id;
    if (question.secret) privateFields.set(key, value);
    else ondraft({ ...draft, [key]: value });
  }

  const answers = $derived.by(() => Object.fromEntries(questions.map(question => {
    const input = field(question);
    const text = input.text ?? "";
    return [question.id, input.choice ?? (question.secret ? text : text.trim())];
  })));
  const ready = $derived(questions.length > 0 && questions.every(({ id }) => Boolean(answers[id])));

  async function respond(skip = false) {
    if (!open || busy || (skip ? !optional : !ready)) return;
    if (await onrespond(skip ? null : answers)) privateFields.clear();
  }
</script>

<section class={["question-card", { open }]} data-testid="user-questions" aria-label={ui.heading} aria-busy={busy}>
  <div class="heading">
    <MessageCircleQuestion size={16} aria-hidden="true" />
    <span>{ui.heading}</span>
    {#if resolution}
      <span class="status" role="status">
        {#if resolution === "answered"}<Check size={14} aria-hidden="true" />{ui.answered}
        {:else}{ui.skipped}{/if}
      </span>
    {/if}
  </div>
  {#each questions as question (question.alias ?? question.id)}
    {@const input = field(question)}
    <fieldset disabled={busy}>
      <legend>
        {#if question.header}<span class="category">{question.header}</span>{/if}
        {question.title}
      </legend>
      {#if open}
        {#if question.choices.length}
          <div class="choices">
            {#each question.choices as choice, index (index)}
              {@const selected = input.choice === choice.label}
              <button
                type="button"
                class="choice"
                aria-pressed={selected}
                onclick={() => setField(question, { choice: choice.label })}
              >
                <span class="indicator">{#if selected}<Check size={13} strokeWidth={3} />{/if}</span>
                <span>
                  {choice.label}
                  {#if choice.description}<span class="description">{choice.description}</span>{/if}
                </span>
              </button>
            {/each}
          </div>
        {/if}
        {#if question.secret}
          <input
            type="password"
            autocomplete="off"
            aria-label={question.title}
            placeholder={ui.placeholder}
            value={input.text ?? ""}
            oninput={(event) => setField(question, { text: event.currentTarget.value })}
          />
        {:else}
          <textarea
            rows={question.choices.length ? 1 : 2}
            aria-label={question.title}
            placeholder={ui.placeholder}
            value={input.text ?? ""}
            oninput={(event) => setField(question, { text: event.currentTarget.value })}
          ></textarea>
        {/if}
      {:else if !resolution && question.choices.length}
        <ul>{#each question.choices as choice, index (index)}<li>{choice.label}</li>{/each}</ul>
      {/if}
    </fieldset>
  {/each}
  {#if open}
    <div class="actions">
      {#if optional}
        <p>{ui.hint}</p>
        <button class="skip" type="button" disabled={busy} onclick={() => void respond(true)}>{ui.skip}</button>
      {/if}
      <button class="submit" type="button" disabled={!ready || busy} onclick={() => void respond()}>
        <Send size={14} aria-hidden="true" />{ui.submit}
      </button>
    </div>
  {/if}
</section>

<style>
  .question-card {
    display: grid;
    gap: 0.7rem;
    min-width: 0;
    padding: 0.85rem 1rem;
    border: 1px solid var(--line);
    border-radius: 1rem;
    background: var(--panel-soft);
    color: var(--ink);
    font-size: 0.875rem;
    overflow-wrap: anywhere;
  }
  .open {
    background: var(--panel-strong);
    border-color: color-mix(in srgb, var(--accent) 38%, var(--line));
  }
  .heading, .status, .actions, button {
    display: flex;
    align-items: center;
    gap: 0.45rem;
  }
  .heading {
    color: color-mix(in srgb, var(--accent) 65%, var(--ink-strong));
    font-size: 0.8rem;
    font-weight: 650;
  }
  .status { margin-left: auto; color: var(--muted); }
  fieldset { min-width: 0; }
  legend { color: var(--ink-strong); font-weight: 600; white-space: pre-line; }
  .category, .description, p, ul { color: var(--muted); font-size: 0.78rem; font-weight: 400; }
  .category, .description { display: block; }
  .choices { display: grid; gap: 0.4rem; margin-top: 0.75rem; }
  button, input, textarea {
    min-width: 0;
    border-radius: 0.7rem;
    padding: 0.6rem 0.75rem;
    line-height: 1.45;
  }
  button { cursor: pointer; font-weight: 600; }
  button:disabled { opacity: 0.55; cursor: default; }
  input, textarea, .choice {
    width: 100%;
    background: var(--panel-soft);
    color: var(--ink-strong);
    border: 1px solid var(--line);
  }
  .choice { align-items: flex-start; gap: 0.65rem; text-align: left; }
  .choice:hover, .choice[aria-pressed="true"] {
    border-color: var(--accent);
    background: var(--accent-soft);
  }
  .indicator {
    display: grid;
    place-items: center;
    width: 1rem;
    height: 1rem;
    flex: none;
    margin-top: 0.12rem;
    border: 1px solid var(--muted);
    border-radius: 50%;
  }
  .choice[aria-pressed="true"] .indicator { color: white; background: #b45309; border-color: #b45309; }
  input, textarea { display: block; margin-top: 0.55rem; resize: vertical; }
  button:focus-visible, input:focus, textarea:focus { outline: 2px solid var(--accent); outline-offset: 2px; }
  .actions { flex-wrap: wrap; justify-content: flex-end; font-size: 0.8rem; }
  p { flex: 1 1 14rem; }
  .skip:hover { background: var(--panel-soft); }
  .submit { background: var(--ink-strong); color: var(--panel-strong); }
  .submit:hover:enabled { opacity: 0.88; }
  @media (max-width: 560px) {
    .question-card { padding: 0.75rem; }
    input, textarea { font-size: 1rem; }
    p { flex-basis: 100%; }
  }
</style>
