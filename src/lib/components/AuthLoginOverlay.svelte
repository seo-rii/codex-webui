<script lang="ts">
  import { ChevronDown, Globe, Terminal } from "lucide-svelte";

  import type { LoginHcaptchaConfig } from "$lib/types";

  type LocaleOption = {
    value: string;
    label: string;
  };

  type UiCopy = {
    appTitle: string;
    loginLede: string;
    language: string;
    password: string;
    signingIn: string;
    signIn: string;
  };

  let {
    ui,
    localeOptions,
    activeLocale,
    loginPassword = $bindable(""),
    loginBusy,
    loginMessage,
    loginHcaptcha,
    loginHcaptchaToken,
    loginHcaptchaContainer = $bindable(null),
    onLocaleChange,
    onSubmit
  }: {
    ui: UiCopy;
    localeOptions: readonly LocaleOption[];
    activeLocale: string;
    loginPassword: string;
    loginBusy: boolean;
    loginMessage: string;
    loginHcaptcha: LoginHcaptchaConfig;
    loginHcaptchaToken: string;
    loginHcaptchaContainer: HTMLDivElement | null;
    onLocaleChange: (locale: string) => void;
    onSubmit: () => void | Promise<void>;
  } = $props();
</script>

<main class="login-page absolute inset-0 z-10 flex flex-col items-center overflow-y-auto p-3 sm:p-6">
  <div class="auth-dialog-card my-auto w-full max-w-[26rem] rounded-3xl border p-5 sm:p-8">
    <div class="mb-6 flex items-center justify-between gap-4">
      <span class="codex-mark" aria-hidden="true"><Terminal size={24} strokeWidth={2.5} /></span>
      <label class="relative flex min-w-0 items-center">
        <Globe size={15} class="pointer-events-none absolute left-2.5" />
        <select
          aria-label={ui.language}
          class="auth-dialog-select max-w-full appearance-none rounded-xl border py-2 pl-8 pr-7 text-[13px] font-medium"
          onchange={(event) => onLocaleChange(event.currentTarget.value)}
          value={activeLocale}
        >
          {#each localeOptions as option (option.value)}
            <option value={option.value}>{option.label}</option>
          {/each}
        </select>
        <ChevronDown size={14} class="pointer-events-none absolute right-2" />
      </label>
    </div>

    <h1 class="text-2xl font-semibold tracking-tight">{ui.appTitle}</h1>
    <p class="mt-1.5 text-sm leading-relaxed">{ui.loginLede}</p>

    <form
      class="mt-6 space-y-4"
      data-testid="login-form"
      onsubmit={(event) => {
        event.preventDefault();
        void onSubmit();
      }}
    >
      <label class="block space-y-2">
        <span class="text-sm font-semibold text-gray-700">{ui.password}</span>
        <input
          bind:value={loginPassword}
          autocomplete="current-password"
          class="auth-dialog-input block w-full rounded-xl border px-3 py-2.5 text-base"
          data-testid="login-password"
          required
          name="password"
          type="password"
        />
      </label>

      {#if loginHcaptcha.enabled && loginHcaptcha.siteKey}
        <div
          bind:this={loginHcaptchaContainer}
          class="auth-dialog-hcaptcha min-h-[82px] overflow-x-auto"
        ></div>
      {/if}

      <button
        class="w-full rounded-xl px-5 py-3 text-sm font-semibold transition-colors disabled:cursor-not-allowed disabled:opacity-60"
        data-testid="login-submit"
        disabled={loginBusy || (loginHcaptcha.enabled && !loginHcaptchaToken)}
        type="submit"
      >
        {loginBusy ? ui.signingIn : ui.signIn}
      </button>
    </form>

    {#if loginMessage}
      <p role="alert" class="auth-dialog-message mt-4 rounded-2xl border border-red-100 bg-red-50 px-4 py-3 text-sm text-red-700">{loginMessage}</p>
    {/if}
  </div>
</main>

<style>
  .login-page {
    background: radial-gradient(ellipse at 50% 15%, var(--accent-soft), transparent 60%), var(--bg);
    color: var(--ink-strong);
  }

  .auth-dialog-card {
    background: var(--panel-strong);
    border-color: var(--line);
    box-shadow: 0 18px 50px -26px var(--shadow-color);
  }

  .codex-mark {
    width: 2.625rem;
    height: 2.625rem;
    border-radius: 0.875rem;
  }

  h1 + p, label {
    color: var(--muted);
  }

  select, input {
    border-color: var(--line);
    background-color: var(--panel-soft);
    color: var(--ink-strong);
  }

  :is(input, select, button):focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }

  button {
    background: var(--ink-strong);
    color: var(--panel-strong);
  }

  button:hover:not(:disabled) {
    background: var(--ink);
  }
</style>
