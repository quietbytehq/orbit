<script lang="ts">
  import { goto } from "$app/navigation";
  import { openUrl } from "@tauri-apps/plugin-opener";
  import { api, asAppError, onSignInQuestion, onSignInStep, onSignInUrl } from "$lib/api";
  import type { AppError, ConnectionTest, ProviderDef, RemoteForm, SignInQuestion, SignInStep } from "$lib/api/types";
  import { text } from "$lib/text/index.svelte";
  import { isValidRemoteName } from "$lib/util/remote";
  import { canSendAnswer, initialAnswer, isCancelled } from "$lib/util/signin";
  import { isFinishing, SLOW_SIGN_IN_MS } from "$lib/util/signin-step";
  import ErrorNote from "./ErrorNote.svelte";
  import FieldInput from "./FieldInput.svelte";

  let { provider, existing = null }: { provider: ProviderDef; existing?: RemoteForm | null } = $props();

  // Each route mounts its own wizard, so reading the props once for the initial state is intended.
  // svelte-ignore state_referenced_locally
  const editing = existing !== null;

  type Step = "name" | "details" | "sign-in" | "result";

  // Edit mode skips straight to the form. Create mode starts with naming the connection.
  // svelte-ignore state_referenced_locally
  let step = $state<Step>(editing ? "details" : "name");
  // svelte-ignore state_referenced_locally
  let name = $state(existing?.name ?? "");
  // svelte-ignore state_referenced_locally
  let values = $state<Record<string, string>>(
    Object.fromEntries(
      provider.fields.map((field) => [field.key, existing?.values[field.key] ?? field.default ?? ""]),
    ),
  );
  let busy = $state(false);
  let error = $state<AppError | string | null>(null);
  let signInUrl = $state<string | null>(null);
  let question = $state<SignInQuestion | null>(null);
  let answer = $state("");
  let answering = $state(false);
  let signInStep = $state<SignInStep | null>(null);
  let slow = $state(false);
  let slowTimer: ReturnType<typeof setTimeout> | undefined;
  let details = $state<string | null>(null);
  let detailsCopied = $state(false);
  const GOOGLE_CLIENT_GUIDE = "https://github.com/quietbytehq/orbit/blob/main/docs/google-client-id.md";

  async function showDetails() {
    detailsCopied = false;
    try {
      details = await api.signInDiagnostics();
      await navigator.clipboard.writeText(details);
      detailsCopied = true;
    } catch {
      // The text stays on screen to copy by hand if the clipboard is not available.
    }
  }
  let result = $state<ConnectionTest | null>(null);
  let savedName = $state<string | null>(null);

  // svelte-ignore state_referenced_locally
  const isBrowser = provider.auth === "browser";
  const nameValid = $derived(isValidRemoteName(name));
  const savedSecrets = $derived(existing?.savedSecrets ?? []);

  // rclone opens its own callback server, so we only need to show and open the sign-in URL it reports.
  $effect(() => {
    if (step !== "sign-in") return;
    let unlisten: (() => void) | undefined;
    onSignInUrl((url) => {
      signInUrl = url;
      openUrl(url).catch(() => {
        // The URL is still shown on screen, so the user can copy it.
      });
    }).then((stop) => (unlisten = stop));
    let unlistenStep: (() => void) | undefined;
    onSignInStep((next) => (signInStep = next)).then((stop) => (unlistenStep = stop));
    let unlistenQuestion: (() => void) | undefined;
    onSignInQuestion((next) => {
      question = next;
      answer = initialAnswer(next.field);
      answering = false;
    }).then((stop) => (unlistenQuestion = stop));
    return () => {
      unlisten?.();
      unlistenQuestion?.();
      unlistenStep?.();
      clearTimeout(slowTimer);
    };
  });

  function nextFromName() {
    error = null;
    if (!nameValid) {
      error = text.s.wizard.nameInvalid;
      return;
    }
    step = isBrowser ? "sign-in" : "details";
  }

  function currentValues(): Record<string, string> {
    return { ...values };
  }

  async function connect() {
    busy = true;
    error = null;
    try {
      await api.createRemote({ providerId: provider.id, name: name.trim(), values: currentValues() });
      savedName = name.trim();
      result = await api.testRemote(savedName);
      step = "result";
    } catch (err) {
      error = asAppError(err);
    } finally {
      busy = false;
    }
  }

  async function signIn() {
    // One sign-in at a time: a second click must not open a second browser tab.
    if (busy) return;
    busy = true;
    error = null;
    signInUrl = null;
    question = null;
    signInStep = null;
    slow = false;
    details = null;
    clearTimeout(slowTimer);
    slowTimer = setTimeout(() => (slow = true), SLOW_SIGN_IN_MS);
    try {
      await api.startBrowserSignIn({ providerId: provider.id, name: name.trim(), values: {} });
      savedName = name.trim();
      result = await api.testRemote(savedName);
      step = "result";
    } catch (err) {
      const failure = asAppError(err);
      error = isCancelled(failure) ? null : failure;
      step = "sign-in";
    } finally {
      busy = false;
      signInUrl = null;
      question = null;
      slow = false;
      clearTimeout(slowTimer);
    }
  }

  async function sendAnswer() {
    if (!question || answering || !canSendAnswer(question.field, answer)) return;
    answering = true;
    try {
      await api.answerSignInQuestion(answer);
      question = null;
    } catch (err) {
      error = asAppError(err);
    } finally {
      answering = false;
    }
  }

  async function cancelSignIn() {
    try {
      await api.cancelBrowserSignIn();
    } catch {
      // Nothing was waiting, so there is nothing to cancel.
    }
    busy = false;
    signInUrl = null;
    question = null;
  }

  async function save() {
    if (!existing) return;
    busy = true;
    error = null;
    result = null;
    try {
      let current = existing.name;
      const newName = name.trim();
      if (newName !== current) {
        current = await api.renameRemote(current, newName);
      }
      if (!isBrowser) {
        await api.updateRemote(current, currentValues());
      }
      savedName = current;
      name = current;
      result = await api.testRemote(current);
    } catch (err) {
      error = asAppError(err);
    } finally {
      busy = false;
    }
  }

  async function retest() {
    if (!existing) return;
    busy = true;
    error = null;
    try {
      result = await api.testRemote(existing.name);
    } catch (err) {
      error = asAppError(err);
    } finally {
      busy = false;
    }
  }
</script>

{#if editing}
  <form class="card" onsubmit={(event) => { event.preventDefault(); void save(); }}>
    <div class="field">
      <label for="remote-name">{text.s.wizard.nameLabel}</label>
      <input id="remote-name" bind:value={name} disabled={busy} spellcheck="false" />
      <p class="help">{text.s.storage.renameHelp}</p>
    </div>

    {#if isBrowser}
      <p class="help">{text.s.wizard.signInOnlyInBrowser(provider.title)}</p>
    {:else}
      {#each provider.fields as field (field.key)}
        <FieldInput {field} bind:value={values[field.key]} savedSecret={savedSecrets.includes(field.key)} disabled={busy} />
      {/each}
    {/if}

    <ErrorNote {error} />
    {#if result}
      {#if result.ok}
        <p class="success" role="status">{result.message}</p>
      {:else}
        <ErrorNote error={{ kind: "rclone", message: result.message, details: result.details }} role="status" />
      {/if}
    {/if}

    <div class="actions">
      <button type="button" class="button" onclick={retest} disabled={busy}>{text.s.wizard.testConnection}</button>
      <button type="submit" class="button primary" disabled={busy || !nameValid}>
        {busy ? text.s.common.saving : text.s.common.save}
      </button>
    </div>
  </form>
{:else}
  <div class="card">
    <ol class="steps" aria-label="Progress">
      <li class:current={step === "name"} class:done={step !== "name"}>{text.s.wizard.steps.name}</li>
      <li class:current={step === "details" || step === "sign-in"} class:done={step === "result"}>
        {isBrowser ? text.s.wizard.steps.signIn : text.s.wizard.steps.details}
      </li>
      <li class:current={step === "result"}>{text.s.wizard.steps.check}</li>
    </ol>

    {#if step === "name"}
      <form onsubmit={(event) => { event.preventDefault(); nextFromName(); }}>
        <div class="field">
          <label for="remote-name">{text.s.wizard.nameQuestion}</label>
          <input id="remote-name" bind:value={name} placeholder={text.s.wizard.namePlaceholder} spellcheck="false" />
          <p class="help">{text.s.wizard.nameHelp}</p>
        </div>
        <ErrorNote {error} />
        <div class="actions">
          <a class="button" href="/remotes/new">{text.s.common.back}</a>
          <button type="submit" class="button primary" disabled={!nameValid}>{text.s.common.continue}</button>
        </div>
      </form>
    {:else if step === "details"}
      <form onsubmit={(event) => { event.preventDefault(); void connect(); }}>
        {#each provider.fields as field (field.key)}
          <FieldInput {field} bind:value={values[field.key]} disabled={busy} />
        {/each}
        <ErrorNote {error} />
        <div class="actions">
          <button type="button" class="button" onclick={() => (step = "name")} disabled={busy}>{text.s.common.back}</button>
          <button type="submit" class="button primary" disabled={busy}>
            {busy ? text.s.wizard.connecting : text.s.wizard.connect}
          </button>
        </div>
      </form>
    {:else if step === "sign-in"}
      <div class="sign-in">
        <h2>{text.s.wizard.signInTitle(provider.title)}</h2>
        {#if busy && question}
          <form onsubmit={(event) => { event.preventDefault(); void sendAnswer(); }}>
            <h3>{text.s.wizard.questionTitle}</h3>
            <p class="help">{text.s.wizard.questionIntro(provider.title)}</p>
            {#if question.problem}
              <ErrorNote error={{ kind: "rclone", message: question.problem, details: question.problemDetails }} role="status" />
            {/if}
            <FieldInput field={question.field} bind:value={answer} disabled={answering} />
            <ErrorNote {error} />
            <div class="actions">
              <button type="button" class="button" onclick={cancelSignIn}>{text.s.common.cancel}</button>
              <button type="submit" class="button primary" disabled={answering || !canSendAnswer(question.field, answer)}>
                {text.s.common.continue}
              </button>
            </div>
          </form>
        {:else if busy}
          <p class="help" role="status">
            {isFinishing(signInStep)
              ? text.s.wizard.signInFinishing
              : signInUrl
                ? text.s.wizard.signInWaiting
                : text.s.wizard.signInStarting}
          </p>
          {#if signInUrl && provider.id === "drive"}
            <p class="help">
              {text.s.wizard.googleBlockedHint}
              <a href={GOOGLE_CLIENT_GUIDE} target="_blank" rel="noopener">{text.s.wizard.googleBlockedLink}</a>.
            </p>
          {/if}
          {#if slow}
            <h3>{text.s.wizard.signInSlowTitle}</h3>
            <p class="help">{text.s.wizard.signInSlowHelp}</p>
            {@render detailsBlock()}
          {/if}
          {#if signInUrl && !isFinishing(signInStep)}
            <p class="url">
              {text.s.wizard.signInLinkIntro} <a href={signInUrl} target="_blank" rel="noopener">{text.s.wizard.signInLink}</a>.
            </p>
          {/if}
          <div class="actions">
            <button type="button" class="button" onclick={cancelSignIn}>{text.s.common.cancel}</button>
          </div>
        {:else}
          <p class="help">{text.s.wizard.signInHelp(provider.tagline)}</p>
          <ErrorNote {error} />
          {#if error}
            {@render detailsBlock()}
          {/if}
          <div class="actions">
            <button type="button" class="button" onclick={() => (step = "name")}>{text.s.common.back}</button>
            <button type="button" class="button primary" onclick={signIn} disabled={busy}>{text.s.wizard.signInButton(provider.title)}</button>
          </div>
        {/if}
      </div>
    {:else if step === "result" && result}
      <div class="outcome">
        {#if result.ok}
          <h2>{text.s.wizard.connected(savedName ?? name)}</h2>
          <p class="success">{result.message}</p>
          <div class="actions">
            <a class="button primary" href="/remotes">{text.s.common.done}</a>
          </div>
        {:else}
          <h2>{text.s.wizard.savedButFailed(savedName ?? name)}</h2>
          <ErrorNote error={{ kind: "rclone", message: result.message, details: result.details }} role="status" />
          <p class="help">{text.s.wizard.savedButFailedHelp}</p>
          <div class="actions">
            <a class="button" href="/remotes">{text.s.wizard.keepForNow}</a>
            <button type="button" class="button primary" onclick={() => goto(`/remotes/${encodeURIComponent(savedName ?? "")}`)}>
              {text.s.wizard.editDetails}
            </button>
          </div>
        {/if}
      </div>
    {/if}
  </div>
{/if}

{#snippet detailsBlock()}
  <div class="details">
    <button type="button" class="button" onclick={showDetails}>{text.s.wizard.detailsButton}</button>
    {#if details}
      <p class="help">{detailsCopied ? text.s.wizard.detailsCopied : text.s.wizard.detailsIntro}</p>
      <textarea readonly rows="10" aria-label={text.s.wizard.detailsButton}>{details}</textarea>
    {/if}
  </div>
{/snippet}

<style>
  .details {
    display: grid;
    gap: 8px;
    margin-top: 12px;
  }
  .details textarea {
    width: 100%;
    font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
    font-size: 12px;
    resize: vertical;
  }

  .card {
    max-width: 560px;
  }
  .field {
    display: flex;
    flex-direction: column;
    gap: 4px;
    margin-bottom: 14px;
  }
  label {
    font-weight: 500;
  }
  input {
    background: var(--control-bg);
    border: 1px solid transparent;
    border-radius: var(--radius-control);
    padding: 6px 9px;
    user-select: text;
  }
  input:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 0;
  }
  .help {
    margin: 0;
    color: var(--text-secondary);
    font-size: 12px;
  }
  .success {
    color: var(--status-synced);
    margin: 0 0 12px;
  }
  .url {
    word-break: break-all;
    font-size: 12px;
  }
  .url a {
    color: var(--accent);
  }
  .actions {
    display: flex;
    justify-content: flex-end;
    gap: 10px;
    margin-top: 6px;
  }
  .steps {
    display: flex;
    gap: 8px;
    list-style: none;
    padding: 0;
    margin: 0 0 18px;
    color: var(--text-secondary);
    font-size: 12px;
  }
  .steps li {
    padding: 3px 10px;
    border-radius: 999px;
    background: var(--control-bg);
  }
  .steps li.current {
    color: var(--accent);
    background: var(--sidebar-selected);
    font-weight: 600;
  }
  .steps li.done {
    color: var(--text-primary);
  }
  h2 {
    font-size: 16px;
    font-weight: 600;
    margin: 0 0 8px;
  }
  .sign-in p,
  .outcome p {
    margin: 0 0 12px;
  }
</style>
