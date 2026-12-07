<script setup lang="ts">
import { store } from "../store";
import { refreshMods } from "../packActions";
import { copyLabel, fileChoiceLabel, fileLabel, groupFiles, type NexusFile } from "../modFiles";
import { showAlert, showConfirm } from "../dialogs";
import { invoke } from "@tauri-apps/api/core";
import { computed, onBeforeUnmount, ref, watch } from "vue";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { Archive, FileArchive, FolderOpen, Puzzle, Trash2, Plus } from 'lucide-vue-next';
import DeployRulesEditor from "./DeployRulesEditor.vue";

const nexusInput = ref("");
// Voice lines being converted to .ogg during an install, which can take a while for big voice packs
const convertProgress = ref<{ done: number; total: number } | null>(null);
const convertPercent = computed(() => {
  const p = convertProgress.value;
  return p && p.total ? Math.round((p.done / p.total) * 100) : 0;
});
let unlistenProgress: UnlistenFn | null = null;
listen<{ stage: string; done: number; total: number }>("install-progress", (e) => {
  if (isInstalling.value) convertProgress.value = { done: e.payload.done, total: e.payload.total };
}).then((fn) => (unlistenProgress = fn));
onBeforeUnmount(() => unlistenProgress?.());
const isInstalling = ref(false);
const errorMsg = ref("");
const installPackId = ref("");
const postInstallAddons = ref<string[]>([]);
// The installed mod's files on Nexus, when its archive matched none of them
const fileChoices = ref<NexusFile[] | null>(null);
const fileSetTo = ref("");
const fileBusy = ref(false);
const postInstallMod = computed(() => store.mods.find((m: any) => m.id === store.postInstallModId));
const fileGroups = computed(() => groupFiles(fileChoices.value ?? []));
// Game files step: shown once for a mod with loose files and no rules, until saved or skipped
const rulesStepDone = ref(false);
const needsRules = computed(() => {
  const mod = postInstallMod.value;
  return !rulesStepDone.value && !!mod?.loose_count && !mod?.deploy?.length;
});

async function rulesSaved() {
  rulesStepDone.value = true;
  await refreshMods();
}

async function askForFileIfUnmatched() {
  const mod = postInstallMod.value;
  if (!mod || mod.installed_file || mod.nexus_mod_id == null) return;
  try {
    const files = await invoke("list_mod_files", { modId: mod.nexus_mod_id }) as NexusFile[];
    if (store.postInstallModId === mod.id && files.length) fileChoices.value = files;
  } catch (e) {
    console.error("Could not list the mod's files:", e);
  }
}

async function pickInstalledFile(event: Event) {
  const select = event.target as HTMLSelectElement;
  const mod = postInstallMod.value;
  if (!mod || !select.value) return;
  fileBusy.value = true;
  errorMsg.value = "";
  try {
    await invoke("set_mod_file", { key: mod.id, fileId: Number(select.value) });
    await refreshMods();
    fileChoices.value = null;
    const updated = postInstallMod.value;
    fileSetTo.value = updated ? fileLabel(updated) || updated.installed_file?.name || "" : "";
  } catch (e: any) {
    errorMsg.value = "Could not set the file: " + e;
  } finally {
    fileBusy.value = false;
  }
}

function resetFilePrompt() {
  fileChoices.value = null;
  fileSetTo.value = "";
  rulesStepDone.value = false;
}
const editablePacks = computed(() => store.packs.filter((p) => !p.source));

watch(() => store.awaitingDropForId, (newId) => {
  if (newId) {
    nexusInput.value = newId;
  }
}, { immediate: true });

function extractModId(input: string): string | null {
  let str = input.trim();
  if (/^\d+$/.test(str)) {
    return str;
  }
  const match = str.match(/(?:mods\/|id=)(\d+)/i);
  if (match && match[1]) {
    return match[1];
  }
  return null;
}

async function startInstall() {
  errorMsg.value = "";
  const archivePath = store.installingModPath;
  if (!archivePath) return;

  const modId = extractModId(nexusInput.value);
  if (!modId) {
    errorMsg.value = "Please enter a valid Nexus Mod ID or URL slice. Example: 3187";
    return;
  }

  const packId = installPackId.value;
  if (packId) {
    const archive = archivePath.split(/[\\/]/).pop();
    const root = store.mods.find((m: any) => m.id === modId);
    const packCopy = store.mods.find((m: any) => m.id === `${packId}/${modId}`);
    const packName = store.packs.find((p) => p.pack_id === packId)?.name ?? packId;
    let question = "";
    if (packCopy) {
      question = `Replaces ${copyLabel(packCopy)} in ${packName} with ${archive}?`;
      if (root) question += " The hand installed copy will be replaced too.";
    } else if (root) {
      question = `Replaces the hand installed copy ${copyLabel(root)} with ${archive}?`;
    }
    if (question && !(await showConfirm(question))) return;
  }

  isInstalling.value = true;
  convertProgress.value = null;
  try {
    console.log("[InstallModal] Starting install for modId:", modId, "path:", archivePath);
    await invoke("install_mod_archive", { 
      archivePath, 
      modId: modId
    });
    
    let postId = modId;
    let moveWarning = "";
    if (packId) {
      try {
        postId = await invoke("move_to_pack", { key: modId, packId });
      } catch (e: any) {
        const msg = String(e);
        const match = msg.match(/^Moved to (\S+)/);
        postId = match ? match[1] : modId;
        moveWarning = match ? msg : "Installed, but could not add to the modpack: " + msg;
      }
    }

    console.log("[InstallModal] Install succeeded, scanning mods...");
    await refreshMods();
    
    console.log("[InstallModal] Setting postInstallModId to:", postId);
    store.postInstallModId = postId;
    resetFilePrompt();
    askForFileIfUnmatched();
    installPackId.value = "";
    if (moveWarning) await showAlert(moveWarning);
    store.installingModPath = null;
    store.awaitingDropForId = null;
    nexusInput.value = "";
  } catch(e: any) {
    console.error("[InstallModal] Install failed:", e);
    errorMsg.value = typeof e === 'string' ? e : JSON.stringify(e);
  } finally {
    isInstalling.value = false;
    convertProgress.value = null;
  }
}

function finishInstall() {
  store.postInstallModId = null;
  resetFilePrompt();
  postInstallAddons.value = [];
  errorMsg.value = "";
}

async function pickPostInstallAddon() {
  if (!store.postInstallModId) return;
  try {
    const file: string | null = await invoke("pick_mod_archive");
    if (file) {
      const added: string[] = await invoke("install_addon", { modId: store.postInstallModId, archivePath: file });
      postInstallAddons.value = [...postInstallAddons.value, ...added];
      await refreshMods();
    }
  } catch (e: any) {
    errorMsg.value = "Failed to add addon: " + e;
  }
}

async function removePostInstallAddon(filename: string) {
  if (!store.postInstallModId) return;
  try {
    await invoke("remove_addon", { modId: store.postInstallModId, filename });
    postInstallAddons.value = postInstallAddons.value.filter(f => f !== filename);
    await refreshMods();
  } catch (e: any) {
    errorMsg.value = "Failed to remove addon: " + e;
  }
}

function cancelInstall() {
  store.installingModPath = null;
  store.awaitingDropForId = null;
  store.postInstallModId = null;
  resetFilePrompt();
  postInstallAddons.value = [];
  nexusInput.value = "";
  installPackId.value = "";
  errorMsg.value = "";
}

async function browseForArchive() {
  try {
    const path: string | null = await invoke("pick_mod_archive");
    if (path) {
      store.installingModPath = path;
    }
  } catch (e) {
    console.error("Failed to pick archive:", e);
  }
}
</script>

<template>
  <div v-if="store.installingModPath || store.awaitingDropForId || store.postInstallModId" class="modal-overlay">
    
    <div v-if="store.postInstallModId" class="install-modal">
      <h2 class="modal-title">Add Optional Files?</h2>
      
      <p class="install-desc">
        Mod installed successfully! You can now add optional addon files (.pak or .zip).
      </p>

      <div v-if="fileChoices" class="input-group">
        <label>Which file did you download?</label>
        <select class="dark-input" :disabled="fileBusy" @change="pickInstalledFile">
          <option value="">Pick a file</option>
          <optgroup v-for="g in fileGroups" :key="g.label" :label="g.label">
            <option v-for="f in g.files" :key="f.file_id" :value="f.file_id" :title="f.file_name">{{ fileChoiceLabel(postInstallMod?.name ?? "", f) }}</option>
          </optgroup>
        </select>
        <span class="file-hint">The archive name did not match a file on Nexus. Skip this to set it later from the mod's details.</span>
      </div>
      <p v-else-if="fileSetTo" class="file-hint">File set to {{ fileSetTo }}.</p>

      <p v-if="postInstallMod && !postInstallMod.pak_count && !postInstallMod.loose_count" class="file-hint">
        This archive had no .pak files and no game files, so turning the mod on does nothing. Check it is the right download.
      </p>

      <div v-if="needsRules" class="input-group">
        <label>Game files</label>
        <p class="file-hint" style="margin: 0 0 0.6rem;">
          This mod has {{ postInstallMod?.loose_count }} files that go in the game folder rather than Paks. Check where they go.
          Skip this to set it up later from the mod's details.
        </p>
        <DeployRulesEditor :mod-key="postInstallMod.id" @saved="rulesSaved" @cancel="rulesStepDone = true" />
      </div>
      
      <div class="addons-post-list" v-if="postInstallAddons.length">
        <div v-for="fname in postInstallAddons" :key="fname" class="addon-post-row">
          <Puzzle :size="14" color="#f59e0b" />
          <span class="addon-post-name">{{ fname.replace('.pak', '') }}</span>
          <button class="addon-post-delete" @click="removePostInstallAddon(fname)">
            <Trash2 :size="14" color="#ef4444" />
          </button>
        </div>
      </div>
      
      <button class="add-addon-modal-btn" @click="pickPostInstallAddon">
        <Plus :size="16" color="#22c55e" /> Browse for Addon
      </button>
      
      <div v-if="errorMsg" class="error-msg">{{ errorMsg }}</div>
      
      <div class="modal-actions">
        <button class="primary-btn" @click="finishInstall">Done</button>
      </div>
    </div>
    
    <div v-else class="install-modal" :class="{ 'waiting-pulse': store.awaitingDropForId && !store.installingModPath }">
      <h2 class="modal-title">Install Mod Archive</h2>
      
      <div v-if="store.installingModPath" class="archive-info">
        <Archive :size="18" color="#f59e0b" />
        <code>{{ store.installingModPath }}</code>
      </div>
      
      <div v-else class="archive-info drop-pulse" style="border-style: dashed; justify-content: center; color: var(--text-muted); flex-direction: column; align-items: center; gap: 0.75rem;">
        <FileArchive :size="32" color="#3b82f6" class="icon" />
        <span>Drop .zip, .7z, .rar or .pak here or browse</span>
        <button class="browse-btn" @click="browseForArchive">
          <FolderOpen :size="14" color="#fbbf24" /> Browse for archive
        </button>
      </div>

      <p class="install-desc" v-if="store.installingModPath">
        To properly track this mod inside the manager with thumbnails and descriptions, we need its <strong>Nexus Mods ID</strong> or website link. 
      </p>
      
      <div class="input-group">
        <label>Nexus Mod URL or ID</label>
        <input 
          v-model="nexusInput" 
          type="text" 
          placeholder="e.g. 3187 or https://www.nexusmods.com/readyornot/mods/3187" 
          class="dark-input" 
          :disabled="isInstalling"
        />
      </div>
      
      <div class="input-group" v-if="editablePacks.length">
        <label>Install into</label>
        <select v-model="installPackId" class="dark-input" :disabled="isInstalling">
          <option value="">None</option>
          <option v-for="p in editablePacks" :key="p.pack_id" :value="p.pack_id">{{ p.name }}</option>
        </select>
      </div>
      
      <div v-if="isInstalling && convertProgress" class="convert-progress">
        <p class="convert-line">Converting voice lines to .ogg: {{ convertProgress.done }} / {{ convertProgress.total }}</p>
        <div class="convert-track"><div class="convert-fill" :style="{ width: convertPercent + '%' }"></div></div>
      </div>

      <div v-if="errorMsg" class="error-msg">{{ errorMsg }}</div>

      <div class="modal-actions">
        <button class="secondary-btn" @click="cancelInstall" :disabled="isInstalling">Cancel</button>
        <button class="primary-btn" @click="startInstall" :disabled="isInstalling || !store.installingModPath">
          {{ isInstalling ? (convertProgress ? 'Converting...' : 'Extracting...') : 'Install Mod' }}
        </button>
      </div>
    </div>
  </div>
</template>

<style scoped>
.convert-progress {
  margin-top: 0.75rem;
}

.convert-line {
  margin: 0 0 0.4rem;
  font-size: 0.85rem;
  color: var(--text-muted);
}

.convert-track {
  height: 6px;
  border-radius: 3px;
  background: var(--bg-card);
  overflow: hidden;
}

.convert-fill {
  height: 100%;
  background: var(--accent-primary);
  transition: width 0.2s;
}

.file-hint {
  display: block;
  margin-top: 0.4rem;
  font-size: 0.8rem;
  color: var(--text-muted);
}

.modal-overlay {
  position: fixed;
  top: 0; left: 0; right: 0; bottom: 0;
  background: rgba(0, 0, 0, 0.6);
  backdrop-filter: blur(8px);
  z-index: 2000;
  display: flex;
  justify-content: center;
  align-items: center;
}

.install-modal {
  background: var(--bg-dark);
  border: 1px solid var(--border-light);
  border-radius: 12px;
  width: 500px;
  padding: 2.5rem;
  box-shadow: 0 25px 50px -12px rgba(0, 0, 0, 1);
  display: flex;
  flex-direction: column;
  transition: all 0.3s ease;
}

.waiting-pulse {
  border-color: rgba(59, 130, 246, 0.5);
  box-shadow: 0 0 40px rgba(59, 130, 246, 0.2);
}

.modal-title {
  margin: 0 0 1.5rem 0;
  color: #fff;
  font-size: 1.5rem;
  font-weight: 700;
  text-align: center;
}

.archive-info {
  background: var(--bg-card);
  padding: 1rem;
  border-radius: 8px;
  border: 1px solid var(--border-dark);
  display: flex;
  align-items: center;
  gap: 0.75rem;
  margin-bottom: 1.5rem;
  word-break: break-all;
  font-family: monospace;
  color: var(--accent-primary);
  font-size: 0.85rem;
}

.install-desc {
  color: var(--text-muted);
  font-size: 0.95rem;
  line-height: 1.5;
  margin-bottom: 2rem;
  text-align: center;
}

.input-group {
  display: flex;
  flex-direction: column;
  gap: 0.5rem;
  margin-bottom: 1.5rem;
}

.input-group label {
  color: var(--text-main);
  font-size: 0.9rem;
  font-weight: 600;
}

.dark-input {
  background-color: rgba(0,0,0,0.3);
  border: 1px solid var(--border-dark);
  color: #fff;
  padding: 0.85rem 1rem;
  border-radius: 6px;
  font-size: 1rem;
  outline: none;
  transition: all 0.2s;
}

.dark-input:focus {
  border-color: var(--accent-primary);
}

.modal-actions {
  display: flex;
  justify-content: flex-end;
  gap: 1rem;
  margin-top: 1rem;
}

.secondary-btn, .primary-btn {
  padding: 0.75rem 1.75rem;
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
  box-shadow: 0 4px 6px -1px rgba(230,29,54,0.3);
}

.primary-btn:hover:not(:disabled) {
  background: var(--accent-hover);
  transform: translateY(-2px);
}

.primary-btn:disabled {
  opacity: 0.5;
  cursor: not-allowed;
}

.error-msg {
  color: #ef4444;
  font-size: 0.85rem;
  margin-bottom: 1rem;
  text-align: center;
}

.browse-btn {
  background: var(--bg-dark);
  border: 1px solid var(--border-light);
  color: var(--text-main);
  padding: 0.5rem 1rem;
  border-radius: 6px;
  font-size: 0.8rem;
  font-weight: 600;
  cursor: pointer;
  transition: border-color 0.2s, background 0.2s;
}

.browse-btn:hover {
  border-color: var(--accent-primary);
  background: var(--bg-hover);
}

.addons-post-list {
  display: flex;
  flex-direction: column;
  gap: 0.4rem;
  margin-bottom: 1rem;
}

.addon-post-row {
  display: flex;
  align-items: center;
  gap: 0.5rem;
  background: var(--bg-card);
  padding: 0.6rem 0.75rem;
  border-radius: 6px;
  border: 1px solid var(--border-dark);
}

.addon-post-name {
  flex: 1;
  font-size: 0.85rem;
  color: var(--text-main);
  font-weight: 500;
}

.addon-post-delete {
  background: none;
  border: none;
  cursor: pointer;
  opacity: 0.5;
  transition: opacity 0.15s;
  display: flex;
  align-items: center;
}

.addon-post-delete:hover {
  opacity: 1;
}

.add-addon-modal-btn {
  width: 100%;
  background: transparent;
  border: 1px dashed var(--border-light);
  color: var(--text-muted);
  padding: 0.75rem;
  border-radius: 8px;
  font-size: 0.9rem;
  font-weight: 600;
  cursor: pointer;
  display: flex;
  align-items: center;
  justify-content: center;
  gap: 0.5rem;
  margin-bottom: 1rem;
  transition: all 0.2s;
}

.add-addon-modal-btn:hover {
  border-color: #22c55e;
  background: rgba(34, 197, 94, 0.05);
  color: var(--text-main);
}
</style>
