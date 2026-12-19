<script setup lang="ts">
import { invoke } from "@tauri-apps/api/core";
import { computed, reactive, ref, watch } from "vue";
import { store, clashText, type ModDetail, type ModState, type SyncChoice, type SyncItem, type SyncPreview } from "../store";
import { alertSyncFailure, syncFork, versionText } from "../packActions";

interface Row {
  id: string;
  name: string;
  tag: string;
  tagClass: string;
  source: string;
  fork: string;
  item?: SyncItem;
}

const pack = computed(() => store.packs.find((p) => p.pack_id === store.forkSyncFor) ?? null);
const preview = ref<SyncPreview | null>(null);
const loading = ref(true);
// Ticked rows and conflict picks, by mod id
const picks = reactive<Record<string, SyncChoice>>({});
const comparing = ref<string | null>(null);
const compareChoice = ref<SyncChoice>("keep");

function ver(m: ModState | null): string {
  return m?.version ?? "no version";
}

// Files replaced without a version bump, as with a manual install of another file of the same mod
function sameVersion(item: SyncItem): boolean {
  return !!item.source && !!item.fork && item.source.version === item.fork.version;
}

function sourceText(item: SyncItem): string {
  switch (item.kind) {
    case "offer_remove": return "removed";
    case "stays_removed": return `${ver(item.source)}, updated`;
    default: return sameVersion(item) ? `${ver(item.source)}, new files` : ver(item.source);
  }
}

function forkText(item: SyncItem): string {
  switch (item.kind) {
    case "take_source": return `${ver(item.fork)}, unchanged`;
    case "add": return "not in your fork";
    case "conflict": return `${ver(item.fork)}, you changed it`;
    case "stays_removed": return "you removed it";
    default: return ver(item.fork);
  }
}

const TAGS: Record<string, [string, string]> = {
  take_source: ["Updated", "t-up"],
  add: ["Added", "t-new"],
  conflict: ["Conflict", "t-con"],
  offer_remove: ["Removed", "t-rem"],
  stays_removed: ["Yours", "t-mine"],
};

function itemRow(item: SyncItem): Row {
  const [tag, tagClass] = TAGS[item.kind];
  return { id: item.mod_id, name: item.name, tag, tagClass, source: sourceText(item), fork: forkText(item), item };
}

const automatic = computed(() => (preview.value?.items ?? []).filter((i) => i.kind === "take_source" || i.kind === "add").map(itemRow));
const needsYou = computed(() => (preview.value?.items ?? []).filter((i) => i.kind === "conflict" || i.kind === "offer_remove").map(itemRow));
const leftAlone = computed<Row[]>(() => {
  const p = preview.value;
  if (!p) return [];
  const removed = p.items.filter((i) => i.kind === "stays_removed").map(itemRow);
  const kept = p.left_alone.map((l) => l.kind === "yours"
    ? { id: l.mod_id, name: l.name, tag: "Yours", tagClass: "t-mine", source: "not in the source", fork: "only in yours" }
    : { id: l.mod_id, name: l.name, tag: "Same", tagClass: "t-mine", source: `${ver(l.source)}, it added it`, fork: `${ver(l.fork)}, same files` });
  return [...kept, ...removed];
});

function leftResult(row: Row): string {
  if (row.item) return "Stays removed";
  return row.tag === "Same" ? "Now shared with the source" : "Kept";
}

const applying = computed(() => (preview.value?.items ?? []).filter((i) => i.kind !== "stays_removed" && picks[i.mod_id] === "take").length);
const hasRows = computed(() => automatic.value.length + needsYou.value.length > 0);

const intro = computed(() => {
  const p = preview.value;
  if (!p) return "";
  const forked = p.forked_version ? `You forked ${versionText(p.forked_version)}.` : "";
  const now = !p.source_version ? ""
    : p.source_version === p.forked_version ? " The source has changed since, without a new version."
    : ` The source is now ${versionText(p.source_version)}.`;
  const update = p.updates_source ? ` Your copy of ${p.source_name} is updated to it first.` : "";
  return `${forked}${now}${update}`.trim();
});

const compareItem = computed(() => (comparing.value ? preview.value?.items.find((i) => i.mod_id === comparing.value) ?? null : null));
const compareDetail = computed(() => (comparing.value ? preview.value?.compare[comparing.value] ?? null : null));

interface DetailLine {
  label: string;
  fork: string;
  source: string;
}

function detailLines(fork: ModDetail, source: ModDetail): DetailLine[] {
  const date = (s: number | null) => (s ? new Date(s * 1000).toLocaleDateString() : "unknown");
  const addons = (a: string[]) => (a.length ? a.join(", ") : "none");
  const files = (n: number | null) => (n === null ? "unknown" : n === 0 ? "none" : String(n));
  return [
    { label: "Version", fork: fork.version ?? "none", source: source.version ?? "none" },
    { label: "File", fork: fork.file ?? "unknown", source: source.file ?? "unknown" },
    { label: "Addons on", fork: addons(fork.addons), source: addons(source.addons) },
    { label: "Game files", fork: files(fork.loose_files), source: files(source.loose_files) },
    { label: "Changed", fork: date(fork.changed), source: date(source.changed) },
  ];
}

const lines = computed(() => (compareDetail.value ? detailLines(compareDetail.value.fork, compareDetail.value.source) : []));

let loadSeq = 0;

async function load(packId: string) {
  const seq = ++loadSeq;
  loading.value = true;
  preview.value = null;
  comparing.value = null;
  for (const key of Object.keys(picks)) delete picks[key];
  try {
    const p = await invoke("fork_sync_preview", { packId }) as SyncPreview;
    if (seq !== loadSeq) return;
    for (const item of p.items) picks[item.mod_id] = item.default_choice;
    preview.value = p;
    loading.value = false;
  } catch (e) {
    console.error("Failed to compare with the source:", e);
    if (seq !== loadSeq) return;
    const failed = pack.value;
    close();
    if (failed) await alertSyncFailure(failed, e);
  }
}

watch(() => store.forkSyncFor, (id) => {
  if (id) load(id);
}, { immediate: true });

watch(pack, (p) => {
  if (!p) close();
});

function close() {
  loadSeq++;
  store.forkSyncFor = null;
}

function toggle(id: string) {
  picks[id] = picks[id] === "take" ? "keep" : "take";
}

function openCompare(id: string) {
  comparing.value = id;
  compareChoice.value = picks[id] ?? "keep";
}

function settleCompare() {
  if (comparing.value) picks[comparing.value] = compareChoice.value;
  comparing.value = null;
}

async function sync() {
  const p = pack.value;
  const shown = preview.value;
  if (!p || !shown || store.inFlight[p.pack_id]) return;
  const choices: [string, SyncChoice][] = shown.items
    .filter((i) => i.kind !== "stays_removed")
    .map((i) => [i.mod_id, picks[i.mod_id] ?? i.default_choice]);
  close();
  await syncFork(p, choices);
}
</script>

<template>
  <div v-if="pack" class="modal-overlay" @click.self="comparing ? (comparing = null) : close()">
    <div v-if="compareItem && compareDetail" class="dialog-modal compare" role="dialog" aria-modal="true">
      <h2 class="modal-title">{{ compareItem.name }}</h2>
      <p class="dialog-message centered">You changed this mod after forking, and the source changed it too. Keep one. The other is not kept.</p>
      <div class="side">
        <button class="choice" :class="{ on: compareChoice === 'keep' }" @click="compareChoice = 'keep'">
          <span class="choice-label">Yours</span>
          <span class="kv">
            <template v-for="line in lines" :key="line.label">
              <span class="kv-label">{{ line.label }}</span>
              <span :class="{ diff: line.fork !== line.source }">{{ line.fork }}</span>
            </template>
          </span>
        </button>
        <button class="choice" :class="{ on: compareChoice === 'take' }" @click="compareChoice = 'take'">
          <span class="choice-label">Source, {{ preview?.source_name }} {{ versionText(preview?.source_version) }}</span>
          <span class="kv">
            <template v-for="line in lines" :key="line.label">
              <span class="kv-label">{{ line.label }}</span>
              <span :class="{ diff: line.fork !== line.source }">{{ line.source }}</span>
            </template>
          </span>
        </button>
      </div>
      <div class="modal-actions">
        <button class="secondary-btn" @click="comparing = null">Back</button>
        <button class="primary-btn" @click="settleCompare">{{ compareChoice === "keep" ? "Keep mine" : "Take the source's" }}</button>
      </div>
    </div>

    <div v-else class="dialog-modal wide" role="dialog" aria-modal="true">
      <h2 class="modal-title">Sync from {{ preview?.source_name ?? "source" }}</h2>
      <p v-if="loading" class="dialog-message centered">Comparing {{ pack.name }} with its source...</p>
      <template v-else-if="preview">
        <p v-if="intro" class="dialog-message centered">{{ intro }}</p>
        <p v-if="!hasRows" class="dialog-message centered">Nothing to sync. Your fork has every change from the source.</p>
        <table class="sync" v-if="hasRows || leftAlone.length">
          <thead>
            <tr><th class="tick-col"></th><th>Mod</th><th>Source</th><th>Your fork</th><th>Result</th></tr>
          </thead>
          <tbody>
            <template v-if="automatic.length">
              <tr class="group"><td colspan="5">Applies on its own</td></tr>
              <tr v-for="row in automatic" :key="row.id">
                <td><input type="checkbox" :checked="picks[row.id] === 'take'" @change="toggle(row.id)" /></td>
                <td>
                  <span class="tag" :class="row.tagClass">{{ row.tag }}</span>{{ row.name }}
                  <div v-if="row.item && clashText(row.item)" class="clash">{{ clashText(row.item) }}</div>
                </td>
                <td>{{ row.source }}</td>
                <td class="muted">{{ row.fork }}</td>
                <td v-if="picks[row.id] !== 'take'" class="muted">Skipped, shows next time</td>
                <td v-else-if="row.item?.kind === 'add'">Add</td>
                <td v-else>Take the source's {{ row.item && sameVersion(row.item) ? "files" : row.source }}</td>
              </tr>
            </template>
            <template v-if="needsYou.length">
              <tr class="group"><td colspan="5">Needs you</td></tr>
              <tr v-for="row in needsYou" :key="row.id">
                <td>
                  <input v-if="row.item?.kind === 'offer_remove'" type="checkbox" :checked="picks[row.id] === 'take'" @change="toggle(row.id)" />
                </td>
                <td>
                  <span class="tag" :class="row.tagClass">{{ row.tag }}</span>{{ row.name }}
                  <div v-if="row.item && clashText(row.item)" class="clash">{{ clashText(row.item) }}</div>
                </td>
                <td :class="{ muted: row.item?.kind === 'offer_remove' }">{{ row.source }}</td>
                <td>{{ row.fork }}</td>
                <td v-if="row.item?.kind === 'conflict'">
                  <select class="pick" v-model="picks[row.id]">
                    <option value="keep">Keep mine</option>
                    <option value="take">Take the source's</option>
                  </select>
                  <button v-if="preview.compare[row.id]" class="link-btn" @click="openCompare(row.id)">Compare</button>
                </td>
                <td v-else>{{ picks[row.id] === "take" ? "Remove" : "Keep, tick to remove" }}</td>
              </tr>
            </template>
            <template v-if="leftAlone.length">
              <tr class="group"><td colspan="5">Left alone</td></tr>
              <tr v-for="row in leftAlone" :key="row.id">
                <td></td>
                <td><span class="tag" :class="row.tagClass">{{ row.tag }}</span>{{ row.name }}</td>
                <td class="muted">{{ row.source }}</td>
                <td>{{ row.fork }}</td>
                <td class="muted">{{ leftResult(row) }}</td>
              </tr>
            </template>
          </tbody>
        </table>
      </template>
      <div class="modal-actions">
        <button class="secondary-btn" @click="close">{{ hasRows ? "Cancel" : "Close" }}</button>
        <button
          v-if="preview && hasRows"
          class="primary-btn"
          :disabled="!!store.inFlight[pack.pack_id]"
          @click="sync"
        >{{ applying === 0 ? "Save choices" : applying === 1 ? "Sync 1 change" : `Sync ${applying} changes` }}</button>
      </div>
    </div>
  </div>
</template>

<style scoped>
.modal-overlay {
  position: fixed;
  inset: 0;
  background: rgba(0, 0, 0, 0.6);
  backdrop-filter: blur(8px);
  z-index: 1100;
  display: flex;
  justify-content: center;
  align-items: center;
}

.dialog-modal {
  background: var(--bg-dark);
  border: 1px solid var(--border-light);
  border-radius: 12px;
  width: 500px;
  max-width: 94vw;
  max-height: 84vh;
  overflow: auto;
  padding: 2rem;
  box-shadow: 0 25px 50px -12px rgba(0, 0, 0, 1);
  display: flex;
  flex-direction: column;
}

.dialog-modal.wide {
  width: 880px;
}

.dialog-modal.compare {
  width: 720px;
}

.modal-title {
  margin: 0 0 1rem;
  color: #fff;
  font-size: 1.5rem;
  font-weight: 700;
  text-align: center;
  overflow-wrap: anywhere;
}

.dialog-message {
  color: var(--text-muted);
  font-size: 0.95rem;
  line-height: 1.5;
  margin: 0 0 1.25rem;
  overflow-wrap: anywhere;
}

.centered {
  text-align: center;
}

.sync {
  width: 100%;
  border-collapse: collapse;
  font-size: 0.85rem;
}

.sync th {
  text-align: left;
  color: var(--text-muted);
  font-size: 0.75rem;
  font-weight: 700;
  text-transform: uppercase;
  padding: 0.4rem 0.5rem;
  border-bottom: 1px solid var(--border-light);
}

.sync td {
  color: var(--text-main);
  padding: 0.45rem 0.5rem;
  border-bottom: 1px solid var(--border-light);
  vertical-align: middle;
}

.sync .tick-col {
  width: 28px;
}

.sync tr.group td {
  color: var(--text-muted);
  font-size: 0.75rem;
  font-weight: 700;
  text-transform: uppercase;
  padding-top: 0.9rem;
  border-bottom: none;
}

.sync td.muted,
.muted {
  color: var(--text-muted);
}

.clash {
  font-size: 0.78rem;
  color: #facc15;
}

.tag {
  display: inline-block;
  border-radius: 99px;
  padding: 0.05rem 0.45rem;
  margin-right: 0.45rem;
  font-size: 0.7rem;
  font-weight: 700;
  border: 1px solid;
}

.t-up {
  color: #3b82f6;
  background: rgba(59, 130, 246, 0.12);
  border-color: rgba(59, 130, 246, 0.5);
}

.t-new {
  color: #22c55e;
  background: rgba(34, 197, 94, 0.12);
  border-color: rgba(34, 197, 94, 0.5);
}

.t-con {
  color: #f59e0b;
  background: rgba(245, 158, 11, 0.12);
  border-color: rgba(245, 158, 11, 0.5);
}

.t-rem {
  color: #fb7185;
  background: rgba(251, 113, 133, 0.12);
  border-color: rgba(251, 113, 133, 0.5);
}

.t-mine {
  color: var(--text-muted);
  background: var(--bg-card);
  border-color: var(--border-light);
}

.pick {
  background: var(--bg-card);
  border: 1px solid var(--border-light);
  border-radius: 6px;
  color: var(--text-main);
  font-size: 0.8rem;
  padding: 0.2rem 0.4rem;
}

.link-btn {
  background: none;
  border: none;
  color: #3b82f6;
  font-size: 0.8rem;
  cursor: pointer;
  margin-left: 0.4rem;
  padding: 0;
}

.link-btn:hover {
  text-decoration: underline;
}

.side {
  display: grid;
  grid-template-columns: 1fr 1fr;
  gap: 1rem;
}

.choice {
  background: var(--bg-card);
  border: 1px solid var(--border-light);
  border-radius: 8px;
  padding: 1rem;
  text-align: left;
  color: var(--text-main);
  cursor: pointer;
  display: flex;
  flex-direction: column;
  gap: 0.6rem;
}

.choice.on {
  border-color: #3b82f6;
  box-shadow: 0 0 0 1px #3b82f6;
}

.choice-label {
  color: var(--text-muted);
  font-size: 0.75rem;
  font-weight: 700;
  text-transform: uppercase;
}

.kv {
  display: grid;
  grid-template-columns: auto 1fr;
  gap: 0.35rem 0.8rem;
  font-size: 0.85rem;
  overflow-wrap: anywhere;
}

.kv-label {
  color: var(--text-muted);
}

.diff {
  color: #f59e0b;
}

.modal-actions {
  display: flex;
  justify-content: flex-end;
  gap: 1rem;
  margin-top: 1.25rem;
}

.secondary-btn,
.primary-btn {
  padding: 0.7rem 1.5rem;
  border-radius: 8px;
  font-weight: 700;
  font-size: 0.95rem;
  cursor: pointer;
  transition: all 0.2s;
  border: none;
}

.secondary-btn {
  background: transparent;
  color: var(--text-muted);
}

.secondary-btn:hover {
  color: #fff;
  background: var(--bg-card);
}

.primary-btn {
  background: var(--accent-primary);
  color: var(--text-main);
}

.primary-btn:hover:not(:disabled) {
  background: var(--accent-hover);
}

.primary-btn:disabled {
  opacity: 0.5;
  cursor: not-allowed;
}
</style>
