<script setup lang="ts">
import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { computed, onMounted, onUnmounted, ref } from "vue";
import { clashText, type PackProgress, type SyncPreview, type UpdateCheck } from "../store";
import { formatSize, progressLine } from "../packActions";

// Matches launch::LaunchCheck
interface LaunchCheck {
  status: "none" | "update" | "fork" | "error";
  pack_id: string | null;
  pack_name: string | null;
  update: UpdateCheck | null;
  fork: SyncPreview | null;
  error: string | null;
  choice: "ask" | "always" | "never";
}

const emit = defineEmits<{ done: [changed: boolean] }>();
let changed = false;

type Step = "checking" | "ask" | "fork" | "updating" | "failed" | "check_failed" | "starting";
const step = ref<Step>("checking");
const check = ref<LaunchCheck | null>(null);
const progress = ref<PackProgress | null>(null);
const failure = ref("");
const alwaysUpdate = ref(false);
const countdown = ref(0);
let timer: ReturnType<typeof setInterval> | undefined;
let unlisten: UnlistenFn | undefined;

const packName = computed(() => check.value?.pack_name ?? "Your pack");
const update = computed(() => check.value?.update ?? null);
const busy = computed(() => failure.value.includes("is busy"));
const fork = computed(() => check.value?.fork ?? null);
const autoRows = computed(() => (fork.value?.items ?? []).filter((i) => i.kind === "take_source" || i.kind === "add"));
const reviewRows = computed(() => (fork.value?.items ?? []).filter((i) => i.kind === "conflict" || i.kind === "offer_remove"));

function finish(delayed = false) {
  stopCountdown();
  if (delayed) {
    step.value = "starting";
    setTimeout(() => emit("done", changed), 800);
  } else {
    emit("done", changed);
  }
}

function stopCountdown() {
  if (timer) clearInterval(timer);
  timer = undefined;
}

// A failed check never holds the game, it starts on its own
function startCountdown() {
  countdown.value = 5;
  stopCountdown();
  timer = setInterval(() => {
    countdown.value -= 1;
    if (countdown.value <= 0) finish();
  }, 1000);
}

async function runCheck() {
  step.value = "checking";
  check.value = await invoke<LaunchCheck>("launch_check");
  if (check.value.status === "none") return finish();
  if (check.value.status === "error") {
    step.value = "check_failed";
    return startCountdown();
  }
  if (check.value.choice === "always") return runUpdate();
  if (check.value.status === "fork") {
    step.value = "fork";
    return;
  }
  step.value = "ask";
}

async function runUpdate() {
  if (!check.value?.pack_id) return finish();
  if (alwaysUpdate.value) {
    await invoke("launch_set_choice", { choice: "always" }).catch((e) => console.error("Failed to save the choice:", e));
  }
  step.value = "updating";
  progress.value = null;
  try {
    if (check.value.status === "fork") {
      // Only the rows a sync applies by itself. Conflicts and removals stay for a review in the manager.
      const choices = autoRows.value.map((i) => [i.mod_id, "take"]);
      await invoke("sync_fork", { packId: check.value.pack_id, choices });
    } else {
      await invoke("launch_update", { packId: check.value.pack_id });
    }
    changed = true;
    finish(true);
  } catch (e) {
    failure.value = String(e);
    step.value = "failed";
  }
}

onMounted(async () => {
  unlisten = await listen<PackProgress>("pack-progress", (e) => {
    if (step.value === "updating" && e.payload.pack_id === check.value?.pack_id) progress.value = e.payload;
  });
  runCheck().catch((e) => {
    console.error("Launch check failed:", e);
    finish();
  });
});

onUnmounted(() => {
  stopCountdown();
  unlisten?.();
});
</script>

<template>
  <div class="launch-prompt">
    <template v-if="step === 'checking'">
      <div class="lp-label">Before you play</div>
      <h2 class="lp-title">Checking {{ packName }} for updates...</h2>
    </template>

    <template v-else-if="step === 'ask' && update">
      <div class="lp-label">Before you play</div>
      <h2 class="lp-title">{{ packName }} has an update</h2>
      <p class="lp-sub">
        {{ update.installed_version ?? "none" }} to {{ update.remote_version ?? "none" }}<template v-if="update.download_bytes">, {{ formatSize(update.download_bytes) }} to download</template>
      </p>
      <div class="lp-changes">
        <div v-for="m in update.changed" :key="'c' + m.key"><span class="lp-tag lp-up">Updated</span>{{ m.name }}<span v-if="m.version" class="lp-ver"> {{ m.version }}</span></div>
        <div v-for="m in update.added" :key="'a' + m.key"><span class="lp-tag lp-new">Added</span>{{ m.name }}</div>
        <div v-for="m in update.removed" :key="'r' + m.key"><span class="lp-tag lp-rem">Removed</span>{{ m.name }}</div>
      </div>
      <label class="lp-check"><input v-model="alwaysUpdate" type="checkbox" /> Don't ask again, always update</label>
      <div class="lp-actions">
        <button class="lp-secondary" @click="finish()">Play without updating</button>
        <button class="lp-primary" autofocus @click="runUpdate">Update and play</button>
      </div>
    </template>

    <template v-else-if="step === 'fork' && fork">
      <div class="lp-label">Before you play</div>
      <h2 class="lp-title">{{ packName }} can sync</h2>
      <p class="lp-sub">
        <template v-if="fork.source_version && fork.source_version !== fork.forked_version">Its source, {{ fork.source_name }}, is now {{ fork.source_version }}.</template>
        <template v-else>Its source, {{ fork.source_name }}, has changed.</template>
        {{ autoRows.length }} {{ autoRows.length === 1 ? "change applies" : "changes apply" }} on {{ autoRows.length === 1 ? "its" : "their" }} own<template v-if="reviewRows.length">, {{ reviewRows.length }} {{ reviewRows.length === 1 ? "needs" : "need" }} you in the manager</template>.
      </p>
      <div class="lp-changes">
        <div v-for="i in autoRows" :key="'s' + i.mod_id">
          <span class="lp-tag" :class="i.kind === 'add' ? 'lp-new' : 'lp-up'">{{ i.kind === "add" ? "Added" : "Updated" }}</span>{{ i.name }}<span v-if="i.kind !== 'add' && i.source?.version" class="lp-ver"> {{ i.fork?.version ?? "?" }} to {{ i.source.version }}</span>
          <div v-if="clashText(i)" class="lp-clash">{{ clashText(i) }}</div>
        </div>
        <div v-for="i in reviewRows" :key="'r' + i.mod_id"><span class="lp-tag lp-con">{{ i.kind === "conflict" ? "Conflict" : "Removed" }}</span>{{ i.name }}<span class="lp-ver"> kept as yours for now</span></div>
      </div>
      <label class="lp-check"><input v-model="alwaysUpdate" type="checkbox" /> Don't ask again, always sync</label>
      <div class="lp-actions">
        <button class="lp-secondary" @click="finish()">Play without syncing</button>
        <button class="lp-primary" autofocus @click="runUpdate">Sync {{ autoRows.length }} and play</button>
      </div>
    </template>

    <template v-else-if="step === 'updating'">
      <div class="lp-label">{{ check?.status === "fork" ? "Syncing" : "Updating" }} {{ packName }}</div>
      <h2 class="lp-title">{{ progress ? progressLine(progress) : "Starting..." }}</h2>
      <div class="lp-bar"><div :style="{ width: progress && progress.total ? `${Math.round((progress.done / progress.total) * 100)}%` : '5%' }"></div></div>
    </template>

    <template v-else-if="step === 'check_failed'">
      <div class="lp-label">Before you play</div>
      <h2 class="lp-title">Could not check for updates</h2>
      <p class="lp-sub">{{ check?.error }}</p>
      <p class="lp-sub lp-small">Starting the game in {{ countdown }}...</p>
      <div class="lp-actions">
        <button class="lp-secondary" @click="stopCountdown(); runCheck()">Try again</button>
        <button class="lp-primary lp-green" autofocus @click="finish()">Play now</button>
      </div>
    </template>

    <template v-else-if="step === 'failed'">
      <div class="lp-label">Updating {{ packName }}</div>
      <h2 class="lp-title" :class="{ 'lp-error': !busy }">{{ busy ? `${packName} is busy` : "The update did not finish" }}</h2>
      <p class="lp-sub">{{ busy ? "The manager is already working on this pack. Try again when it finishes." : failure }}</p>
      <p v-if="!busy" class="lp-sub">{{ packName }} is still on {{ update?.installed_version ?? "its old version" }} and works as before.</p>
      <div class="lp-actions">
        <button class="lp-secondary" @click="runUpdate">{{ busy ? "Try again" : "Retry" }}</button>
        <button class="lp-primary lp-green" autofocus @click="finish()">{{ busy ? "Play now" : `Play on ${update?.installed_version ?? "the old version"}` }}</button>
      </div>
    </template>

    <template v-else-if="step === 'starting'">
      <div class="lp-label">{{ packName }} is up to date</div>
      <h2 class="lp-title">Starting Ready or Not...</h2>
    </template>
  </div>
</template>

<style scoped>
.launch-prompt {
  display: flex;
  flex-direction: column;
  gap: 0.25rem;
}

.lp-label {
  font-size: 0.72rem;
  text-transform: uppercase;
  color: var(--text-muted);
  font-weight: 700;
}

.lp-title {
  margin: 0.2rem 0 0.4rem;
  font-size: 1.3rem;
  font-weight: 700;
  color: var(--text-main);
}

.lp-title.lp-error {
  color: #fb7185;
}

.lp-sub {
  color: var(--text-muted);
  font-size: 0.9rem;
  margin: 0 0 0.5rem;
  overflow-wrap: anywhere;
}

.lp-small {
  font-size: 0.8rem;
}

.lp-changes {
  background: var(--bg-card);
  border: 1px solid var(--border-light);
  border-radius: 8px;
  padding: 0.6rem 0.8rem;
  font-size: 0.85rem;
  max-height: 260px;
  overflow-y: auto;
  color: var(--text-main);
}

.lp-changes div {
  padding: 0.2rem 0;
}

.lp-tag {
  display: inline-block;
  font-size: 0.68rem;
  font-weight: 800;
  padding: 0.1rem 0.45rem;
  border-radius: 4px;
  margin-right: 0.5rem;
  text-transform: uppercase;
}

.lp-up {
  background: rgba(59, 130, 246, 0.18);
  color: #3b82f6;
}

.lp-new {
  background: rgba(34, 197, 94, 0.18);
  color: #22c55e;
}

.lp-rem {
  background: rgba(251, 113, 133, 0.18);
  color: #fb7185;
}

.lp-con {
  background: rgba(250, 204, 21, 0.18);
  color: #facc15;
}

.lp-clash {
  color: #facc15;
  font-size: 0.78rem;
}

.lp-ver {
  color: var(--text-muted);
  font-size: 0.8rem;
}

.lp-check {
  display: flex;
  align-items: center;
  gap: 0.5rem;
  color: var(--text-muted);
  font-size: 0.85rem;
  margin-top: 0.75rem;
  cursor: pointer;
}

.lp-bar {
  height: 8px;
  background: var(--bg-card);
  border-radius: 4px;
  overflow: hidden;
  margin: 0.5rem 0;
}

.lp-bar > div {
  height: 100%;
  background: var(--accent-primary);
  transition: width 0.3s;
}

.lp-actions {
  display: flex;
  justify-content: flex-end;
  gap: 0.6rem;
  margin-top: 1.1rem;
  flex-wrap: wrap;
}

.lp-primary,
.lp-secondary {
  padding: 0.65rem 1.2rem;
  border-radius: 8px;
  font-weight: 700;
  font-size: 0.9rem;
  cursor: pointer;
  border: none;
}

.lp-primary:focus-visible,
.lp-secondary:focus-visible,
:global(body[data-pad]) .lp-primary:focus,
:global(body[data-pad]) .lp-secondary:focus,
:global(body[data-pad]) .lp-check input:focus {
  outline: 2px solid var(--text-main);
  outline-offset: 2px;
}

.lp-secondary {
  background: transparent;
  color: var(--text-muted);
}

.lp-secondary:hover {
  color: var(--text-main);
  background: var(--bg-card);
}

.lp-primary {
  background: var(--accent-primary);
  color: #fff;
}

.lp-primary:hover {
  background: var(--accent-hover);
}

.lp-green {
  background: linear-gradient(135deg, #22c55e 0%, #16a34a 100%);
}

.lp-green:hover {
  background: linear-gradient(135deg, #2ae06b 0%, #19bd56 100%);
}
</style>
