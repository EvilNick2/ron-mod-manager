<script setup lang="ts">
import { invoke } from "@tauri-apps/api/core";
import { computed, onMounted, ref, watch } from "vue";
import { FolderOpen, Plus, Trash2 } from "lucide-vue-next";

// Matches loose::DeployRule
interface DeployRule {
  from: string;
  to: string;
}

const props = defineProps<{ modKey: string }>();
const emit = defineEmits<{ saved: []; cancel: [] }>();

const folders = ref<{ path: string; files: number }[]>([]);
const rows = ref<DeployRule[]>([]);
const loading = ref(true);
const saving = ref(false);
const error = ref("");

onMounted(async () => {
  try {
    const setup = await invoke("deploy_setup", { key: props.modKey }) as {
      folders: { path: string; files: number }[];
      rules: DeployRule[];
      guesses: DeployRule[];
    };
    folders.value = setup.folders;
    const start = setup.rules.length ? setup.rules : setup.guesses;
    rows.value = start.length ? start.map((r) => ({ ...r })) : [{ from: setup.folders[0]?.path ?? "", to: "" }];
  } catch (e) {
    error.value = "Could not read the mod's files: " + e;
  } finally {
    loading.value = false;
  }
});

// Files under no rule's folder, which stay out of the game
const unplaced = computed(() => {
  const tops = folders.value.filter((f) => !f.path.includes("/"));
  const total = tops.reduce((n, f) => n + f.files, 0);
  const covered = rows.value
    .filter((r) => r.from && !rows.value.some((o) => o !== r && o.from && r.from.startsWith(o.from + "/")))
    .reduce((n, r) => n + (folders.value.find((f) => f.path === r.from)?.files ?? 0), 0);
  return Math.max(0, total - covered);
});

// Matches loose::Clash
const clashes = ref<{ name: string; files: number }[]>([]);
let clashTimer: ReturnType<typeof setTimeout> | undefined;

function cleaned(): DeployRule[] {
  return rows.value
    .map((r) => ({ from: r.from.trim(), to: r.to.trim().replace(/^[\\/]+|[\\/]+$/g, "").replace(/\\/g, "/") }))
    .filter((r) => r.from || r.to);
}

watch(rows, () => {
  clearTimeout(clashTimer);
  clashTimer = setTimeout(async () => {
    const rules = cleaned().filter((r) => r.from && r.to);
    try {
      clashes.value = await invoke("deploy_clashes", { key: props.modKey, rules });
    } catch (e) {
      console.error("Failed to check for clashes:", e);
    }
  }, 300);
}, { deep: true });

function addRow() {
  rows.value.push({ from: folders.value[0]?.path ?? "", to: "" });
}

async function browse(row: DeployRule) {
  error.value = "";
  try {
    const picked: string | null = await invoke("pick_game_subfolder", { start: row.to.trim() || null });
    if (picked) row.to = picked;
  } catch (e) {
    error.value = String(e);
  }
}

function removeRow(i: number) {
  rows.value.splice(i, 1);
}

async function save() {
  error.value = "";
  const rules = cleaned();
  if (rules.some((r) => !r.from || !r.to)) {
    error.value = "Each row needs a mod folder and a game folder.";
    return;
  }
  saving.value = true;
  try {
    await invoke("set_deploy_rules", { key: props.modKey, rules });
    emit("saved");
  } catch (e) {
    error.value = String(e);
  } finally {
    saving.value = false;
  }
}
</script>

<template>
  <div class="rules-editor">
    <p v-if="loading" class="rules-hint">Reading the mod's files...</p>
    <template v-else>
      <div v-for="(row, i) in rows" :key="i" class="rule-row">
        <label class="rule-label">From the mod</label>
        <select v-model="row.from" class="rule-input">
          <option v-for="f in folders" :key="f.path" :value="f.path">{{ f.path }} ({{ f.files }} files)</option>
        </select>
        <label class="rule-label">To the game folder</label>
        <div class="rule-to">
          <input v-model="row.to" class="rule-input" placeholder="ReadyOrNot/Content/VO_MOD/SWATJudge" spellcheck="false" />
          <button class="rule-remove" title="Browse the game folder" @click="browse(row)"><FolderOpen :size="14" color="#3b82f6" /></button>
          <button class="rule-remove" title="Remove" @click="removeRow(i)"><Trash2 :size="14" color="#ef4444" /></button>
        </div>
      </div>
      <button class="rule-add" @click="addRow"><Plus :size="14" color="#22c55e" /> Add a folder</button>
      <p v-if="unplaced" class="rules-hint warn">{{ unplaced }} of the mod's files are in no folder above and stay out of the game.</p>
      <p v-for="c in clashes" :key="c.name" class="rules-hint warn">
        {{ c.name }} already places {{ c.files }} of these files. Only one of them can be on at a time.
      </p>
      <p v-if="error" class="rules-error">{{ error }}</p>
      <div class="rule-actions">
        <button class="secondary-btn" :disabled="saving" @click="emit('cancel')">Cancel</button>
        <button class="primary-btn" :disabled="saving" @click="save">{{ saving ? "Saving..." : "Save" }}</button>
      </div>
    </template>
  </div>
</template>

<style scoped>
.rules-editor {
  display: flex;
  flex-direction: column;
  gap: 0.6rem;
}

.rule-row {
  display: flex;
  flex-direction: column;
  gap: 0.25rem;
  padding: 0.6rem;
  border: 1px solid var(--border-light);
  border-radius: 8px;
}

.rule-label {
  font-size: 0.72rem;
  font-weight: 700;
  text-transform: uppercase;
  color: var(--text-muted);
}

.rule-input {
  width: 100%;
  box-sizing: border-box;
  background: var(--bg-card);
  border: 1px solid var(--border-light);
  color: var(--text-main);
  padding: 0.45rem 0.55rem;
  border-radius: 6px;
  font-size: 0.82rem;
}

.rule-to {
  display: flex;
  gap: 0.35rem;
  align-items: center;
}

.rule-remove,
.rule-add {
  display: inline-flex;
  align-items: center;
  gap: 0.35rem;
  background: none;
  border: 1px dashed var(--border-light);
  border-radius: 6px;
  color: var(--text-muted);
  cursor: pointer;
  padding: 0.4rem 0.6rem;
}

.rule-remove {
  border-style: solid;
}

.rules-hint {
  margin: 0;
  font-size: 0.8rem;
  color: var(--text-muted);
}

.rules-hint.warn {
  color: #facc15;
}

.rules-error {
  margin: 0;
  font-size: 0.82rem;
  color: #fb7185;
}

.rule-actions {
  display: flex;
  justify-content: flex-end;
  gap: 0.5rem;
}

.primary-btn,
.secondary-btn {
  padding: 0.45rem 0.9rem;
  border-radius: 6px;
  font-weight: 600;
  cursor: pointer;
  border: 1px solid var(--border-light);
}

.primary-btn {
  background: var(--accent-primary);
  border-color: var(--accent-primary);
  color: white;
}

.secondary-btn {
  background: var(--bg-card);
  color: var(--text-main);
}
</style>
