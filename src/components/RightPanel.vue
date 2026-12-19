<script setup lang="ts">
import { store } from "../store";
import { refreshMods, isLinked, allowProgramFiles } from "../packActions";
import { addonDisplayName, addonFileLabel, categoryNote, copyLabel, fileChoiceLabel, fileLabel, groupFiles, type NexusFile } from "../modFiles";
import { showAlert, showConfirm } from "../dialogs";
import { invoke } from "@tauri-apps/api/core";
import { ref, computed, watch } from "vue";
import { ExternalLink, Download, PackageSearch, X, Plus, Puzzle, Trash2, Pencil, FolderTree } from 'lucide-vue-next';
import DeployRulesEditor from "./DeployRulesEditor.vue";
import PackDetails from './PackDetails.vue';

const isToggling = ref(false);
const errorMsg = ref("");
const isImageEnlarged = ref(false);
const isAddonsExpanded = ref(true);

async function toggleActiveMod() {
  if (!store.selectedMod) return;
  errorMsg.value = "";
  isToggling.value = true;
  
  const id = store.selectedMod.id;
  const newState = !store.selectedMod.enabled;
  
  try {
    if (newState && !(await allowProgramFiles(store.selectedMod))) return;
    await invoke("toggle_mod", { modId: id, enable: newState });
    await reselect(id);
  } catch (e: any) {
    errorMsg.value = "Error: " + e;
  } finally {
    isToggling.value = false;
  }
}

async function downloadOnlineMod() {
  if (!store.selectedMod || store.selectedMod.nexus_mod_id == null) return;
  
  const url = `https://www.nexusmods.com/readyornot/mods/${store.selectedMod.nexus_mod_id}?tab=files`;
  
  try {
    await invoke("open_browser_url", { url });
    store.awaitingDropForId = store.selectedMod.id;
  } catch (e: any) {
    errorMsg.value = "Failed to launch browser: " + e;
  }
}

async function pickAddonFile() {
  if (!store.selectedMod) return;
  try {
    const file: string | null = await invoke("pick_mod_archive");
    if (file) {
      await invoke("install_addon", { modId: store.selectedMod.id, archivePath: file });
      await refreshMods();
    }
  } catch (e: any) {
    errorMsg.value = "Failed to add addon: " + e;
  }
}

async function toggleAddon(filename: string, enable: boolean) {
  if (!store.selectedMod) return;
  try {
    await invoke("toggle_addon", { modId: store.selectedMod.id, filename, enable });
    await refreshMods();
  } catch (e: any) {
    errorMsg.value = "Addon toggle failed: " + e;
  }
}

async function deleteAddon(filename: string) {
  if (!store.selectedMod) return;
  if (!(await showConfirm(`Remove addon "${filename}"?`, { danger: true, confirmLabel: "Remove" }))) return;
  try {
    await invoke("remove_addon", { modId: store.selectedMod.id, filename });
    await refreshMods();
  } catch (e: any) {
    errorMsg.value = "Failed to remove addon: " + e;
  }
}

const locked = computed(() => !!store.selectedMod?.pack && isLinked(store.selectedMod.pack.pack_id));

const editablePacks = computed(() => store.packs.filter((p) => !p.source));

const alsoIn = computed(() => {
  const sel = store.selectedMod;
  if (!sel || sel.is_online || sel.nexus_mod_id == null) return [];
  return store.mods.filter((m: any) => m.nexus_mod_id === sel.nexus_mod_id && m.id !== sel.id);
});

const editingRules = ref(false);

async function rulesSaved() {
  editingRules.value = false;
  const id = store.selectedMod?.id;
  if (id) await reselect(id);
}

const fileChoices = ref<NexusFile[] | null>(null);
const fileBusy = ref(false);
// The addon the file picker is for, null for the mod's own file
const pickerAddon = ref<string | null>(null);

// A linked pack's files come from its creator
const canSetFile = computed(() => {
  const mod = store.selectedMod;
  return !!mod && !mod.is_online && mod.nexus_mod_id != null && !(mod.pack && isLinked(mod.pack.pack_id));
});

watch(() => store.selectedMod?.id, () => { fileChoices.value = null; pickerAddon.value = null; editingRules.value = false; });

// Other mods that place the same game files, matches loose::Clash
const ruleClashes = ref<{ name: string; files: number }[]>([]);
watch(() => [store.selectedMod?.id, JSON.stringify(store.selectedMod?.deploy ?? [])], async ([id]) => {
  ruleClashes.value = [];
  const mod = store.selectedMod;
  if (!mod || mod.is_online || !mod.deploy?.length) return;
  try {
    const found = await invoke("deploy_clashes", { key: id, rules: null }) as { name: string; files: number }[];
    if (store.selectedMod?.id === id) ruleClashes.value = found;
  } catch (e) {
    console.error("Failed to check for clashes:", e);
  }
}, { immediate: true });

const installedFileText = computed(() => {
  const mod = store.selectedMod;
  const file = mod?.installed_file;
  if (!mod || !file) return "";
  const note = categoryNote(file);
  return (fileLabel(mod) || file.name) + (note ? ` (${note})` : "");
});

const choiceGroups = computed(() => groupFiles(fileChoices.value ?? []));

async function openFilePicker(addon: string | null = null) {
  const mod = store.selectedMod;
  if (!mod || fileBusy.value) return;
  errorMsg.value = "";
  fileChoices.value = null;
  pickerAddon.value = addon;
  fileBusy.value = true;
  try {
    fileChoices.value = await invoke("list_mod_files", { modId: mod.nexus_mod_id, forAddon: addon !== null }) as NexusFile[];
  } catch (e: any) {
    errorMsg.value = "Could not list the mod's files on Nexus: " + e;
  } finally {
    fileBusy.value = false;
  }
}

async function pickFile(event: Event) {
  const select = event.target as HTMLSelectElement;
  const fileId = Number(select.value);
  const mod = store.selectedMod;
  if (!mod || !select.value) return;
  errorMsg.value = "";
  fileBusy.value = true;
  try {
    if (pickerAddon.value === null) {
      await invoke("set_mod_file", { key: mod.id, fileId });
    } else {
      await invoke("set_addon_file", { key: mod.id, filename: pickerAddon.value, fileId });
    }
    fileChoices.value = null;
    pickerAddon.value = null;
    await reselect(mod.id);
  } catch (e: any) {
    errorMsg.value = "Could not set the file: " + e;
  } finally {
    fileBusy.value = false;
  }
}

async function reselect(newKey: string) {
  await refreshMods();
  store.selectedMod = store.mods.find((m: any) => m.id === newKey) ?? null;
}

async function handleMoveError(e: any): Promise<boolean> {
  const msg = String(e);
  const match = msg.match(/^Moved to (\S+)/);
  if (!match) return false;
  await reselect(match[1]);
  await showAlert(msg);
  return true;
}

async function addToPack(event: Event) {
  const select = event.target as HTMLSelectElement;
  const packId = select.value;
  select.value = "";
  const sel = store.selectedMod;
  if (!sel || !packId) return;
  errorMsg.value = "";
  const pack = store.packs.find((p) => p.pack_id === packId);
  const existing = store.mods.find((m: any) =>
    m.pack?.pack_id === packId && sel.nexus_mod_id != null && m.nexus_mod_id === sel.nexus_mod_id);
  if (existing && !(await showConfirm(`Replaces ${copyLabel(existing)} in ${pack?.name ?? packId} with ${copyLabel(sel)}?`))) return;
  try {
    const newKey: string = await invoke("move_to_pack", { key: sel.id, packId });
    await reselect(newKey);
  } catch (e: any) {
    if (!(await handleMoveError(e))) errorMsg.value = "Failed to add to modpack: " + e;
  }
}

async function removeFromPack() {
  const sel = store.selectedMod;
  if (!sel) return;
  errorMsg.value = "";
  try {
    let newKey: string;
    try {
      newKey = await invoke("remove_from_pack", { key: sel.id, replaceRoot: false });
    } catch (e: any) {
      if (String(e) !== "root-exists") throw e;
      if (await showConfirm("A hand installed copy already exists. Replace it with this one?", { confirmLabel: "Replace", cancelLabel: "No" })) {
        newKey = await invoke("remove_from_pack", { key: sel.id, replaceRoot: true });
      } else {
        if (!(await showConfirm("Delete this pack copy instead?", { danger: true, confirmLabel: "Delete" }))) return;
        await invoke("delete_mod", { modId: sel.id });
        await refreshMods();
        return;
      }
    }
    await reselect(newKey);
  } catch (e: any) {
    if (!(await handleMoveError(e))) errorMsg.value = "Failed to remove from modpack: " + e;
  }
}

const cleanDescription = computed(() => {
  if (!store.selectedMod || !store.selectedMod.description) return "No description provided.";
  let text: string = store.selectedMod.description;
  
  text = text.replace(/<[^>]*>?/gm, '');
  text = text.replace(/\[\/?.*?\]/g, '');
  text = text.replace(/&#92;/g, '\\');
  text = text.replace(/&amp;/g, '&');
  text = text.replace(/&quot;/g, '"');
  text = text.replace(/&lt;/g, '<');
  text = text.replace(/&gt;/g, '>');
  
  return text.trim();
});
</script>

<template>
  <PackDetails v-if="store.selectedPack" />

  <aside class="right-panel" v-else-if="store.selectedMod">
    <div class="panel-header">
      <h2>{{ store.selectedMod.name }}</h2>
      <a v-if="store.selectedMod.nexus_mod_id != null" href="#" class="external-link" title="View on Nexus Mods" @click.prevent="invoke('open_browser_url', { url: `https://www.nexusmods.com/readyornot/mods/${store.selectedMod.nexus_mod_id}` })">
        <ExternalLink :size="18" color="#3b82f6" />
      </a>
    </div>
    
    <img 
      :src="store.selectedMod.thumbnail_url || 'https://images.unsplash.com/photo-1579566346927-c68383817a25?auto=format&fit=crop&q=80&w=600&h=400'" 
      alt="Detail" 
      class="detail-banner" 
      @click="isImageEnlarged = true"
      title="Click to Enlarge"
    />
    
    <div class="mod-description-panel">
      {{ cleanDescription }}
    </div>

    <div class="detail-content">
      <div class="detail-row">
        <span class="detail-label">Author</span>
        <span class="detail-value">{{ store.selectedMod.author }}</span>
      </div>
      <div class="detail-row" v-if="store.selectedMod.version">
        <span class="detail-label">Version</span>
        <span class="detail-value">{{ store.selectedMod.version }}</span>
      </div>
      <div class="detail-row" v-if="!store.selectedMod.is_online">
        <span class="detail-label">File</span>
        <span class="detail-value file-value">
          <span v-if="fileBusy && pickerAddon === null" class="file-loading">Loading files...</span>
          <span v-else-if="store.selectedMod.installed_file" :title="store.selectedMod.installed_file.file_name">{{ installedFileText }}</span>
          <span v-else>Unknown</span>
          <button
            v-if="canSetFile && !(fileChoices && pickerAddon === null) && !fileBusy"
            class="edit-file-btn"
            :title="store.selectedMod.installed_file ? 'Change file' : 'Set file'"
            @click="openFilePicker()"
          >
            <Pencil :size="13" />
          </button>
        </span>
      </div>
      <select v-if="fileChoices && pickerAddon === null" class="pack-select file-select" :disabled="fileBusy" @change="pickFile">
        <option value="">Which file is installed?</option>
        <optgroup v-for="g in choiceGroups" :key="g.label" :label="g.label">
          <option v-for="f in g.files" :key="f.file_id" :value="f.file_id" :title="f.file_name">{{ fileChoiceLabel(store.selectedMod.name, f) }}</option>
        </optgroup>
      </select>
      
      <div class="detail-row" v-if="store.selectedMod.pack">
        <span class="detail-label">Modpack</span>
        <span class="detail-value">{{ [store.selectedMod.pack.name, store.selectedMod.pack.version].filter(Boolean).join(" ") }}</span>
      </div>
      <div class="detail-row" v-if="alsoIn.length">
        <span class="detail-label">Also in</span>
        <span class="detail-value">
          <a v-for="m in alsoIn" :key="m.id" href="#" class="also-in-link" @click.prevent="store.selectedMod = m">{{ m.pack ? m.pack.name : 'Hand installed' }}</a>
        </span>
      </div>

      <template v-if="store.selectedMod.is_online">
        <div class="detail-row">
          <span class="detail-label">Downloads</span>
          <span class="detail-value">{{ (store.selectedMod.download_count || 0).toLocaleString() }}</span>
        </div>
        <div class="detail-row">
          <span class="detail-label">Endorsements</span>
          <span class="detail-value">{{ (store.selectedMod.endorsement_count || 0).toLocaleString() }}</span>
        </div>
        <div class="detail-row" v-if="store.selectedMod.updated_at">
          <span class="detail-label">Last Updated</span>
          <span class="detail-value">{{ new Date(store.selectedMod.updated_at).toLocaleDateString() }}</span>
        </div>
        <div class="detail-row" v-if="store.selectedMod.created_at">
          <span class="detail-label">Created</span>
          <span class="detail-value">{{ new Date(store.selectedMod.created_at).toLocaleDateString() }}</span>
        </div>
      </template>
      
      <div class="detail-row" v-if="!store.selectedMod.is_online">
        <span class="detail-label">Category</span>
        <span class="detail-value">Weapons</span>
      </div>
      
      <div v-if="errorMsg" class="error-msg">{{ errorMsg }}</div>

      <div class="action-footer" style="margin-top: 1rem;">
        <button 
          v-if="store.selectedMod.is_online"
          class="deploy-btn" 
          style="border-color: #3b82f6; background: rgba(59, 130, 246, 0.1);"
          @click="downloadOnlineMod"
        >
          <Download :size="18" color="#3b82f6" />
          Download via Browser
        </button>
        
        <button 
          v-else
          class="deploy-btn" 
          :class="{ 'is-enabled': store.selectedMod.enabled }"
          @click="toggleActiveMod"
          :disabled="isToggling"
        >
          <span class="status-indicator"></span>
          {{ isToggling ? 'Syncing...' : (store.selectedMod.enabled ? 'Enabled (Deployed)' : 'Disabled') }}
        </button>
      </div>

      <select
        v-if="!store.selectedMod.is_online && !store.selectedMod.pack && editablePacks.length"
        class="pack-select"
        @change="addToPack"
      >
        <option value="">Add to modpack</option>
        <option v-for="p in editablePacks" :key="p.pack_id" :value="p.pack_id">{{ p.name }}</option>
      </select>
      <button
        v-if="!store.selectedMod.is_online && store.selectedMod.pack && !locked"
        class="pack-btn"
        @click="removeFromPack"
      >
        Remove from modpack
      </button>

      <div v-if="!store.selectedMod.is_online && store.selectedMod.loose_count" class="game-files-section">
        <div class="game-files-header">
          <FolderTree :size="15" color="#facc15" />
          <span>Game files</span>
          <span class="game-files-count">{{ store.selectedMod.loose_count }}</span>
        </div>
        <DeployRulesEditor v-if="editingRules" :mod-key="store.selectedMod.id" @saved="rulesSaved" @cancel="editingRules = false" />
        <template v-else>
          <p v-if="!store.selectedMod.deploy?.length" class="game-files-unset">
            Not set up. These files go in the game folder, not Paks, and do nothing until you say where.
          </p>
          <div v-for="r in store.selectedMod.deploy" :key="r.from" class="game-files-rule" :title="`${r.from} to ${r.to}`">
            <span class="rule-from">{{ r.from }}</span>
            <span class="rule-arrow">to</span>
            <span class="rule-to-path">{{ r.to }}</span>
          </div>
          <p v-for="c in ruleClashes" :key="c.name" class="game-files-unset">
            Clashes with {{ c.name }}, which places {{ c.files }} of the same files. Only one of them can be on at a time.
          </p>
          <button v-if="!locked" class="add-addon-btn" @click="editingRules = true">
            {{ store.selectedMod.deploy?.length ? "Change where they go" : "Set up game files" }}
          </button>
        </template>
      </div>

      <div v-if="!store.selectedMod.is_online" class="addons-section">
        <div class="addons-header" @click="isAddonsExpanded = !isAddonsExpanded">
          <Puzzle :size="16" color="#f59e0b" />
          <span>Optional Addons</span>
          <span class="addon-count" v-if="store.selectedMod.addons?.length">{{ store.selectedMod.addons.length }}</span>
          <span class="expand-arrow" :class="{ expanded: isAddonsExpanded }">▸</span>
        </div>
        
        <div v-if="isAddonsExpanded" class="addons-list">
          <div v-if="!store.selectedMod.addons?.length" class="no-addons">
            No addons installed
          </div>
          <template v-for="addon in store.selectedMod.addons" :key="addon.filename">
          <div class="addon-row" :class="{ picking: fileChoices && pickerAddon === addon.filename }" @contextmenu.prevent="!locked && toggleAddon(addon.filename, !addon.enabled)">
            <span v-if="locked" class="addon-toggle addon-locked" :class="{ 'addon-enabled': addon.enabled }">
              <span class="addon-dot"></span>
            </span>
            <button 
              v-else
              class="addon-toggle" 
              :class="{ 'addon-enabled': addon.enabled }"
              @click="toggleAddon(addon.filename, !addon.enabled)"
              :title="addon.enabled ? 'Disable' : 'Enable'"
            >
              <span class="addon-dot"></span>
            </button>
            <span class="addon-text">
              <span class="addon-name" :title="addon.filename">{{ addonDisplayName(addon.filename) }}</span>
              <span v-if="fileBusy && pickerAddon === addon.filename" class="addon-file">Loading files...</span>
              <span v-else-if="addon.file" class="addon-file" :title="addon.file.file_name">{{ addonFileLabel(store.selectedMod.name, addon.file) }}</span>
              <span v-else-if="store.selectedMod.nexus_mod_id != null" class="addon-file addon-file-unknown">File unknown</span>
            </span>
            <button
              v-if="canSetFile && !fileBusy && !(fileChoices && pickerAddon === addon.filename)"
              class="edit-file-btn"
              :title="addon.file ? 'Change file' : 'Set file'"
              @click="openFilePicker(addon.filename)"
            >
              <Pencil :size="13" />
            </button>
            <button v-if="!locked" class="addon-delete" @click="deleteAddon(addon.filename)" title="Remove addon">
              <Trash2 :size="14" color="#ef4444" />
            </button>
          </div>
          <select v-if="fileChoices && pickerAddon === addon.filename" class="pack-select file-select" :disabled="fileBusy" @change="pickFile">
            <option value="">Pick a file</option>
            <optgroup v-for="g in choiceGroups" :key="g.label" :label="g.label">
          <option v-for="f in g.files" :key="f.file_id" :value="f.file_id" :title="f.file_name">{{ fileChoiceLabel(store.selectedMod.name, f) }}</option>
        </optgroup>
          </select>
          </template>
          <button v-if="!locked" class="add-addon-btn" @click="pickAddonFile">
            <Plus :size="14" color="#22c55e" /> Add Addon
          </button>
        </div>
      </div>
    </div>
  </aside>
  
  <aside class="right-panel empty-panel" v-else>
    <div style="text-align:center; color: var(--text-muted); opacity: 0.5;">
      <PackageSearch :size="48" color="#94a3b8" style="margin-bottom: 1rem;" />
      <p>Select a mod from the grid to view details.</p>
    </div>
  </aside>

  <teleport to="body">
    <transition name="fade">
      <div v-if="isImageEnlarged && store.selectedMod" class="lightbox-overlay" @click="isImageEnlarged = false">
        <button class="lightbox-close">
          <X :size="24" color="#ffffff" />
        </button>
        <img :src="store.selectedMod.thumbnail_url || 'https://images.unsplash.com/photo-1579566346927-c68383817a25?auto=format&fit=crop&q=80&w=1200&h=800'" class="lightbox-img" @click.stop />
      </div>
    </transition>
  </teleport>
</template>

<style scoped>
.right-panel {
  background-color: var(--bg-dark);
  border-left: 1px solid var(--border-dark);
  display: flex;
  flex-direction: column;
}

.panel-header {
  padding: 1.5rem;
  display: flex;
  justify-content: space-between;
  align-items: center;
}

.panel-header h2 {
  margin: 0;
  font-size: 1.15rem;
  font-weight: 700;
  color: #fff;
  line-height: 1.4;
  word-wrap: break-word;
  overflow-wrap: break-word;
}

.external-link {
  color: var(--accent-primary);
  text-decoration: none;
  font-weight: bold;
  font-size: 1.2rem;
}

.detail-banner {
  width: 100%;
  height: 220px;
  object-fit: cover;
  border-bottom: 2px solid var(--border-light);
  cursor: zoom-in;
  transition: filter 0.2s;
}

.detail-banner:hover {
  filter: brightness(1.15);
}

.detail-content {
  padding: 1.5rem;
  display: flex;
  flex-direction: column;
  gap: 1.2rem;
}

.detail-row {
  display: flex;
  justify-content: space-between;
  align-items: center;
  border-bottom: 1px solid var(--border-light);
  padding-bottom: 0.75rem;
}

.detail-label {
  color: var(--text-muted);
  font-size: 0.8rem;
  font-weight: 700;
  text-transform: uppercase;
}

.detail-value {
  color: var(--text-main);
  font-size: 0.95rem;
  font-weight: 600;
}

.mod-description-panel {
  padding: 1.25rem 1.5rem;
  color: var(--text-main);
  font-size: 0.95rem;
  line-height: 1.5;
  text-align: left;
  border-bottom: 1px solid var(--border-dark);
  max-height: 200px;
  overflow-y: auto;
}

/* Beautiful custom scrollbar for the description */
.mod-description-panel::-webkit-scrollbar {
  width: 6px;
}
.mod-description-panel::-webkit-scrollbar-track {
  background: var(--bg-dark);
}
.mod-description-panel::-webkit-scrollbar-thumb {
  background: var(--border-light);
  border-radius: 4px;
}
.mod-description-panel::-webkit-scrollbar-thumb:hover {
  background: var(--text-muted);
}

.empty-panel {
  justify-content: center;
  align-items: center;
}

.deploy-btn {
  width: 100%;
  background: var(--bg-card);
  border: 1px solid var(--border-light);
  color: var(--text-main);
  padding: 1rem;
  border-radius: 8px;
  font-size: 1.05rem;
  font-weight: 700;
  text-transform: uppercase;
  letter-spacing: 1px;
  cursor: pointer;
  transition: all 0.2s;
  display: flex;
  align-items: center;
  justify-content: center;
  gap: 0.75rem;
}

.deploy-btn:hover {
  background: var(--bg-hover);
}

.status-indicator {
  width: 12px;
  height: 12px;
  border-radius: 50%;
  background: var(--text-muted);
  box-shadow: 0 0 10px rgba(255,255,255,0.1);
  transition: all 0.3s;
}

.deploy-btn.is-enabled {
  border-color: #10b981;
  background: rgba(16, 185, 129, 0.1);
}

.deploy-btn.is-enabled .status-indicator {
  background: #10b981;
  box-shadow: 0 0 15px rgba(16, 185, 129, 0.8);
}

.error-msg {
  color: #fb7185;
  font-size: 0.85rem;
  line-height: 1.4;
  margin-top: 0.5rem;
}

.also-in-link {
  display: block;
  color: var(--accent-primary);
  text-align: right;
  text-decoration: none;
}

.also-in-link:hover {
  text-decoration: underline;
}

.file-value {
  display: inline-flex;
  align-items: center;
  gap: 0.4rem;
}

.file-loading {
  color: var(--text-muted);
}

.edit-file-btn {
  display: inline-flex;
  align-items: center;
  background: none;
  border: none;
  padding: 0.15rem;
  border-radius: 4px;
  color: var(--text-muted);
  cursor: pointer;
  line-height: 0;
  /* Lines up with the cap height of the value text, which sits above its line box centre */
  transform: translateY(-2px);
}

.edit-file-btn svg {
  display: block;
}

.edit-file-btn:hover {
  color: var(--accent-primary);
  background: var(--bg-hover);
}

.file-select {
  margin-bottom: 0.75rem;
}

.pack-select, .pack-btn {
  width: 100%;
  background-color: var(--bg-card);
  border: 1px solid var(--border-light);
  color: var(--text-main);
  padding: 0.6rem;
  border-radius: 8px;
  font-size: 0.9rem;
  font-weight: 600;
  cursor: pointer;
}

.pack-btn:hover {
  background: var(--bg-hover);
}

/* Lightbox Modal Styles */
.lightbox-overlay {
  position: fixed;
  top: 0;
  left: 0;
  right: 0;
  bottom: 0;
  background: rgba(5, 5, 8, 0.9);
  backdrop-filter: blur(10px);
  z-index: 99999;
  display: flex;
  justify-content: center;
  align-items: center;
  cursor: zoom-out;
}

.lightbox-img {
  max-width: 90vw;
  max-height: 90vh;
  object-fit: contain;
  border-radius: 8px;
  box-shadow: 0 20px 50px rgba(0,0,0,0.8);
  border: 1px solid var(--border-light);
  cursor: default;
}

.lightbox-close {
  position: absolute;
  top: 1.5rem;
  right: 2rem;
  background: rgba(0,0,0,0.5);
  border: 1px solid var(--border-light);
  color: white;
  width: 44px;
  height: 44px;
  border-radius: 50%;
  font-size: 2rem;
  display: flex;
  justify-content: center;
  align-items: center;
  cursor: pointer;
  transition: all 0.2s;
}

.lightbox-close:hover {
  background: var(--accent-primary);
  transform: scale(1.1);
}

.addons-section {
  margin-top: 1rem;
  padding: 0 1.5rem 1.5rem;
}

.addons-header {
  display: flex;
  align-items: center;
  gap: 0.5rem;
  cursor: pointer;
  color: var(--text-muted);
  font-size: 0.85rem;
  font-weight: 700;
  text-transform: uppercase;
  letter-spacing: 0.5px;
  padding: 0.5rem 0;
  user-select: none;
}

.addon-count {
  background: rgba(245, 158, 11, 0.2);
  color: #f59e0b;
  font-size: 0.7rem;
  padding: 0.25rem 0.6rem;
  border-radius: 99px;
  font-weight: 700;
  display: flex;
  align-items: center;
  justify-content: center;
  min-width: 1.25rem;
  line-height: 1;
}

.expand-arrow {
  margin-left: auto;
  transition: transform 0.2s;
  font-size: 0.8rem;
}

.expand-arrow.expanded {
  transform: rotate(90deg);
}

.addons-list {
  display: flex;
  flex-direction: column;
  gap: 0.4rem;
  margin-top: 0.25rem;
}

.no-addons {
  color: var(--text-muted);
  font-size: 0.8rem;
  opacity: 0.6;
  padding: 0.25rem 0;
}

.addon-row {
  display: flex;
  align-items: center;
  gap: 0.5rem;
  padding: 0.35rem 0.5rem;
  border-radius: 6px;
  transition: background 0.15s;
}

.addon-row:hover {
  background: rgba(255, 255, 255, 0.03);
}

.addon-row.picking {
  background: rgba(255, 255, 255, 0.06);
}

.addon-toggle {
  background: none;
  border: none;
  cursor: pointer;
  padding: 0.2rem;
  display: flex;
  align-items: center;
}

.addon-locked {
  cursor: default;
}

.addon-dot {
  width: 10px;
  height: 10px;
  border-radius: 50%;
  background: var(--text-muted);
  transition: all 0.2s;
}

.addon-enabled .addon-dot {
  background: #22c55e;
  box-shadow: 0 0 8px rgba(34, 197, 94, 0.6);
}

.game-files-section {
  margin-top: 1.25rem;
  padding: 0.75rem;
  border: 1px solid var(--border-light);
  border-radius: 10px;
  display: flex;
  flex-direction: column;
  gap: 0.5rem;
}

.game-files-header {
  display: flex;
  align-items: center;
  gap: 0.45rem;
  font-size: 0.8rem;
  font-weight: 700;
  text-transform: uppercase;
  color: var(--text-muted);
}

.game-files-count {
  margin-left: auto;
  font-size: 0.75rem;
  color: var(--text-main);
}

.game-files-unset {
  margin: 0;
  font-size: 0.82rem;
  color: #facc15;
}

.game-files-rule {
  display: flex;
  flex-direction: column;
  font-size: 0.8rem;
  padding: 0.4rem 0.5rem;
  background: rgba(255, 255, 255, 0.03);
  border-radius: 6px;
  overflow: hidden;
}

.rule-from,
.rule-to-path {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.rule-arrow {
  font-size: 0.7rem;
  color: var(--text-muted);
}

.addon-text {
  flex: 1;
  min-width: 0;
  display: flex;
  flex-direction: column;
}

.addon-file {
  font-size: 0.72rem;
  color: var(--text-muted);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.addon-file-unknown {
  color: #facc15;
}

.addon-name {
  font-size: 0.85rem;
  color: var(--text-main);
  font-weight: 500;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.addon-delete {
  background: none;
  border: none;
  cursor: pointer;
  opacity: 0;
  transition: opacity 0.15s;
  padding: 0.2rem;
  display: flex;
  align-items: center;
}

.addon-row:hover .addon-delete {
  opacity: 1;
}

.addon-delete:hover {
  transform: scale(1.15);
}

.add-addon-btn {
  background: transparent;
  border: 1px dashed var(--border-light);
  color: var(--text-muted);
  padding: 0.4rem;
  border-radius: 6px;
  font-size: 0.8rem;
  font-weight: 600;
  cursor: pointer;
  display: flex;
  align-items: center;
  justify-content: center;
  gap: 0.3rem;
  margin-top: 0.25rem;
  transition: all 0.2s;
}

.add-addon-btn:hover {
  border-color: #22c55e;
  background: rgba(34, 197, 94, 0.05);
  color: var(--text-main);
}
</style>
