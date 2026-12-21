<script setup lang="ts">
import { invoke } from "@tauri-apps/api/core";
import { store } from "../store";
import { refreshMods, loadServers, signInServer, signOutServer, hostOf, checkPackUpdates, acceptInvite, formatSize } from "../packActions";
import { showAlert, showChoice, showConfirm } from "../dialogs";
import { computed, onMounted, onUnmounted, ref } from "vue";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { listen } from "@tauri-apps/api/event";
import { X, Globe, Crosshair, Info } from 'lucide-vue-next';

const activeTab = ref("Global");
const pendingGamePath = ref("");
const pendingLaunchOptions = ref("");
const serverBusy = ref<Record<string, "in" | "out">>({});
const reportPackUse = ref(true);
const packUseBlocked = ref(false);
const backups = ref<{ files: number; bytes: number } | null>(null);
const restoring = ref(false);

// Matches steam::LaunchStatus
interface LaunchStatus {
  error: string | null;
  account: number | null;
  options: string;
  enabled: boolean;
  stale_path: boolean;
  other_account: number | null;
  steam_running: boolean;
}
const launchStatus = ref<LaunchStatus | null>(null);
const launchChoice = ref<"ask" | "always" | "never">("ask");

async function setLaunchChoice(choice: "ask" | "always" | "never") {
  try {
    await invoke("launch_set_choice", { choice });
    launchChoice.value = choice;
  } catch (e) {
    await showAlert("Could not save the choice: " + e);
  }
}
const launchBusy = ref(false);

async function loadLaunchStatus() {
  try {
    launchStatus.value = await invoke("steam_launch_status");
  } catch (e) {
    console.error("Failed to read the Steam launch options:", e);
  }
}

// Matches steam::STEAM_RUNNING
const STEAM_RUNNING = "Steam is running";

async function setLaunchCheck(on: boolean) {
  const status = launchStatus.value;
  if (!status || status.error || (status.enabled === on && !status.stale_path)) return;
  launchBusy.value = true;
  try {
    try {
      launchStatus.value = await invoke("set_launch_check", { on });
    } catch (e) {
      if (String(e) !== STEAM_RUNNING) throw e;
      const ok = await showConfirm(
        `Steam saves its settings when it exits, so it has to be closed while the manager changes Ready or Not's launch options. Steam starts again afterwards, and your own options are kept.\n\nNow: ${status.options || "(none)"}`,
        { title: "Restart Steam?", confirmLabel: "Restart Steam and continue" },
      );
      if (!ok) return;
      const closed: boolean = await invoke("close_steam");
      if (!closed) {
        await showAlert("Steam did not close. Exit it from its menu, then try again.");
        return;
      }
      try {
        launchStatus.value = await invoke("set_launch_check", { on });
      } finally {
        await invoke("start_steam").catch((e) => console.error("Failed to start Steam:", e));
      }
    }
  } catch (e) {
    await showAlert("Could not change the launch options: " + e);
  } finally {
    launchBusy.value = false;
    if (!launchStatus.value || launchStatus.value === status) await loadLaunchStatus();
  }
}

async function loadBackups() {
  try {
    backups.value = await invoke("game_file_backups");
  } catch (e) {
    console.error("Failed to read game file backups:", e);
  }
}

async function restoreAllGameFiles() {
  const ok = await showConfirm(
    "Turns off every mod that placed files in the game folder and puts back every game file they replaced. Continue?",
    { danger: true, confirmLabel: "Restore all" },
  );
  if (!ok) return;
  restoring.value = true;
  try {
    const r: { turned_off: string[]; restored: number; failed: string[]; left: number } = await invoke("restore_all_game_files");
    const lines = [
      r.turned_off.length ? `Turned off: ${r.turned_off.join(", ")}.` : "No mod had game files placed.",
      `Game files put back: ${r.restored}.`,
      ...r.failed.map((f) => `Could not: ${f}`),
      ...(r.left ? [`${r.left} files are still in the backups folder with no mod to put them back for.`] : []),
    ];
    await showAlert(lines.join("\n"));
    await refreshMods();
  } catch (e) {
    await showAlert("Restore failed: " + e);
  } finally {
    restoring.value = false;
    await loadBackups();
  }
}

// Matches vfs::LinkInfo
type LinkInfo = {
  kind: "symlink" | "hard_link" | "copy";
  mods_drive: string | null;
  game_drive: string | null;
  game_free: number | null;
  game_total: number | null;
  mods_size: number | null;
};
const linkInfo = ref<LinkInfo | null>(null);
// Set once the user opens the Developer Mode page, until links work
const devOpened = ref(false);
const relinkNote = ref("");
const relinkFailed = ref(false);
const stillCopying = ref(false);

async function loadLinkInfo(recheck = false) {
  try {
    const was = linkInfo.value?.kind;
    linkInfo.value = await invoke<LinkInfo>("mods_link_kind", { recheck });
    stillCopying.value = recheck && linkInfo.value.kind === "copy";
    if (was === "copy" && linkInfo.value.kind !== "copy") {
      devOpened.value = false;
      await relink();
    }
  } catch (e) {
    linkInfo.value = null;
    console.error("Could not check how mods are linked:", e);
  }
}

async function relink() {
  try {
    const r = await invoke<{ files: number; freed: number | null }>("relink_mods");
    relinkFailed.value = false;
    if (r.files === 0) {
      relinkNote.value = "";
      return;
    }
    const drive = linkInfo.value?.game_drive ?? "the game drive";
    relinkNote.value = r.freed
      ? `Your mods now link instead of copying. ${formatSize(r.freed)} freed on ${drive}.`
      : "Your mods now link instead of copying.";
  } catch (e) {
    relinkFailed.value = true;
    relinkNote.value = `Your mods are still copies in the game: ${e}`;
  }
}

async function openDeveloperMode() {
  try {
    await invoke("open_developer_settings");
    devOpened.value = true;
  } catch (e) {
    await showAlert("Could not open Windows Settings: " + e);
  }
}

const copyNote = computed(() => {
  const info = linkInfo.value;
  if (!info || info.kind !== "copy") return "";
  if (info.mods_drive && info.game_drive && info.mods_drive !== info.game_drive) {
    return `Your mods are on ${info.mods_drive} and the game is on ${info.game_drive}, so turning a mod on copies it to ${info.game_drive}.`;
  }
  return "The game's drive cannot link files, so turning a mod on copies it.";
});

// Moving the mods needs 15% of the game drive left free afterwards
const roomOnGameDrive = computed(() => {
  const info = linkInfo.value;
  if (info?.game_free == null || info.game_total == null || info.mods_size == null) return true;
  return info.game_free - info.mods_size >= 0.15 * info.game_total;
});

// Where a move to the game drive puts the mods, when they fit there
const moveTarget = computed(() => {
  const info = linkInfo.value;
  if (!info?.game_drive || !info.mods_drive || info.game_drive === info.mods_drive || !roomOnGameDrive.value) return "";
  return `${info.game_drive}\\RoN Mod Manager`;
});

const devModeNote = computed(() => {
  const keep = linkInfo.value?.mods_drive ? ` and keep them on ${linkInfo.value.mods_drive}` : "";
  const lead = moveTarget.value ? `Or turn on Developer Mode to link them${keep}.` : `Turn on Developer Mode to link them instead${keep}.`;
  return `${lead} Developer Mode is a Windows setting that also lets apps from outside the Store install. Its switch is under For developers.`;
});

const tooFullNote = computed(() => {
  const drive = linkInfo.value?.game_drive;
  return drive && !roomOnGameDrive.value ? `${drive} is too full to hold your mods folder, so they cannot move there.` : "";
});

// After the Developer Mode page is opened, coming back to the manager checks again
let stopFocusWatch: (() => void) | null = null;
onMounted(async () => {
  stopFocusWatch = await getCurrentWindow().onFocusChanged(({ payload: focused }) => {
    if (focused && devOpened.value) loadLinkInfo(true);
  });
});
onUnmounted(() => stopFocusWatch?.());

onMounted(async () => {
  loadServers();
  loadLinkInfo();
  loadBackups();
  loadLaunchStatus();
  try {
    store.defaultModStoragePath = await invoke("get_default_storage_path");
    
    const config: any = await invoke("load_config");
    reportPackUse.value = config.report_pack_use !== false;
    launchChoice.value = config.launch_update_choice === "always" || config.launch_update_choice === "never" ? config.launch_update_choice : "ask";
    packUseBlocked.value = await invoke("pack_use_blocked");
    if (config.mod_storage_path) {
      store.modStoragePathStore = config.mod_storage_path;
    }
    
    const key: string | null = await invoke("get_api_key");
    if (key) {
      store.apiKeyStore = key;
    }

    if (config.game_domain) {
      store.gameDomainStore = config.game_domain;
    }

    pendingGamePath.value = store.gamePathStore;
    pendingLaunchOptions.value = store.launchOptionsStore;
  } catch (error) {
    console.error(error);
  }
});

async function manualPickGame() {
  try {
    const folder: string | null = await invoke("pick_game_folder");
    if (folder) {
      pendingGamePath.value = folder;
    }
  } catch (e) {
    console.error(e);
  }
}

async function openGamePath() {
  try {
    await invoke("open_game_path");
  } catch (e) {
    console.error("Failed to open game path:", e);
    await showAlert("Could not open folder: " + e);
  }
}

async function pickStorageFolder() {
  try {
    const folder: string | null = await invoke("pick_storage_folder");
    if (!folder || folder === (store.modStoragePathStore || store.defaultModStoragePath)) return;
    if (store.mods.length > 0) {
      const choice = await showChoice(
        `Move your mods to ${folder}, or start with an empty folder there? Starting empty turns off the mods that are on now.`,
        [
          { label: "Move my mods", value: "move" },
          { label: "Start empty", value: "empty" },
        ],
        { title: "Change mods folder" },
      );
      if (choice === "move") return moveModsTo(folder, false);
      if (choice !== "empty") return;
      await invoke("toggle_all_mods", { enable: false });
    }
    store.modStoragePathStore = folder;
    const config: any = await invoke("load_config");
    config.mod_storage_path = folder;
    await invoke("save_config", { config });
    await refreshMods();
    await loadLinkInfo();
  } catch (e) {
    await showAlert("Could not change the mods folder: " + e);
  }
}

// Set while the mods folder moves, with the bytes copied so far when it is copied
const moving = ref<{ done: number; total: number } | null>(null);

async function moveModsTo(base: string, ask = true) {
  if (ask) {
    const size = linkInfo.value?.mods_size;
    const what = size ? `your mods folder (${formatSize(size)})` : "your mods folder";
    const ok = await showConfirm(
      `Move ${what} to ${base}? Mods that are on are taken out of the game while they move and put back after.`,
      { title: "Move mods", confirmLabel: "Move" },
    );
    if (!ok) return;
  }
  moving.value = { done: 0, total: 0 };
  const stop = await listen<{ done: number; total: number }>("mods-move-progress", (e) => {
    moving.value = e.payload;
  });
  try {
    const notes = await invoke<string[]>("move_mods_folder", { newBase: base });
    store.modStoragePathStore = base;
    if (notes.length) await showAlert(notes.join("\n"), "Mods moved");
  } catch (e) {
    await showAlert(String(e), "Mods not moved");
  } finally {
    stop();
    moving.value = null;
    await refreshMods();
    await loadLinkInfo();
  }
}

const movePercent = computed(() => {
  const m = moving.value;
  return m && m.total > 0 ? Math.round((m.done / m.total) * 100) : 0;
});

async function saveGameConfig() {
  try {
    store.gamePathStore = pendingGamePath.value;
    store.launchOptionsStore = pendingLaunchOptions.value;
    
    const config: any = await invoke("load_config");
    config.game_path = pendingGamePath.value;
    config.launch_options = pendingLaunchOptions.value;
    
    await invoke("save_config", { config });
    await loadLinkInfo();
  } catch (e) {
    console.error("Failed to save game config", e);
  }
}

async function signIn(base: string) {
  serverBusy.value[base] = "in";
  try {
    if (await signInServer(base)) checkPackUpdates();
  } catch (e) {
    console.error("Pack server sign-in failed:", e);
    await showAlert("Failed to sign in: " + e);
  } finally {
    delete serverBusy.value[base];
  }
}

async function signOut(base: string) {
  serverBusy.value[base] = "out";
  try {
    await signOutServer(base);
  } catch (e) {
    console.error("Pack server sign-out failed:", e);
    await showAlert("Failed to sign out: " + e);
  } finally {
    delete serverBusy.value[base];
  }
}

async function toggleBlur(state: boolean) {
  store.isBlurEnabled = state;
  try {
    const config: any = await invoke("load_config");
    config.enable_blur = state;
    await invoke("save_config", { config });
  } catch(e) {
    console.error("Failed to save blur config", e);
  }
}

async function toggleReportPackUse(state: boolean) {
  try {
    await invoke("set_report_pack_use", { on: state });
    reportPackUse.value = state;
  } catch(e) {
    console.error("Failed to save pack use config", e);
    await showAlert("Failed to save the pack use setting: " + e);
  }
}
</script>

<template>
  <div v-if="store.isSettingsOpen" class="modal-overlay" @click.self="store.isSettingsOpen = false">
    <div class="settings-modal">
      <button class="close-btn" @click="store.isSettingsOpen = false">
        <X :size="20" color="#94a3b8" />
      </button>
      <h2 class="modal-title">Settings</h2>
      
      <div class="settings-tabs">
        <button class="tab-btn" :class="{ active: activeTab === 'Global' }" @click="activeTab = 'Global'">
          <Globe :size="18" color="#3b82f6" /> Global
        </button>
        <button class="tab-btn" :class="{ active: activeTab === 'Game' }" @click="activeTab = 'Game'">
          <Crosshair :size="18" :color="activeTab === 'Game' ? '#ffffff' : '#ef4444'" /> Game Settings
        </button>
      </div>

      <div class="settings-content">
        <template v-if="activeTab === 'Global'">
          <div class="settings-section col-span-full">
            <h3>Local Mod Storage Location <Info :size="14" color="#3b82f6" class="info-icon" /></h3>
            <p class="settings-desc">Select the master folder where mods are saved. A `ReadyOrNot` child folder is generated here automatically.</p>
            <div class="path-picker-row">
              <button class="action-btn" :disabled="!!moving" @click="pickStorageFolder">Change</button>
              <input type="text" readonly :value="store.modStoragePathStore || store.defaultModStoragePath" placeholder="Default System Storage..." class="path-input" />
            </div>
            <div v-if="moving" class="move-progress">
              <p class="settings-desc">Moving your mods{{ moving.total ? ` (${movePercent}%)` : "" }}...</p>
              <div class="move-track"><div class="move-fill" :style="{ width: movePercent + '%' }"></div></div>
              <button class="action-btn" @click="invoke('cancel_mods_move')">Cancel</button>
            </div>
            <div v-else-if="copyNote" class="link-warn">
              <p class="settings-desc">{{ copyNote }}</p>
              <template v-if="moveTarget">
                <p class="settings-desc">Move your mods to {{ moveTarget }} to link them there.</p>
                <div class="link-actions">
                  <button class="action-btn" @click="moveModsTo(moveTarget)">Move mods to {{ linkInfo?.game_drive }}</button>
                </div>
              </template>
              <p class="settings-desc">{{ devModeNote }}</p>
              <p v-if="tooFullNote" class="settings-desc">{{ tooFullNote }}</p>
              <div class="link-actions">
                <button class="action-btn" @click="openDeveloperMode">Open Developer Mode settings</button>
                <template v-if="devOpened">
                  <span class="settings-desc">Turned it on?</span>
                  <button class="action-btn" @click="loadLinkInfo(true)">Check again</button>
                </template>
              </div>
              <p v-if="stillCopying" class="settings-desc">Links still do not work. Make sure the Developer Mode switch is on.</p>
            </div>
            <div v-if="relinkNote" class="link-done" :class="{ 'link-warn': relinkFailed }">
              <p class="settings-desc">{{ relinkNote }}</p>
              <button v-if="relinkFailed" class="action-btn" @click="relink">Try again</button>
            </div>
          </div>
          
          <div class="settings-section">
            <h3>Nexus Mods API Configuration <Info :size="14" color="#3b82f6" class="info-icon" /></h3>
            <p class="settings-desc" style="margin-bottom: 1rem;">Your API Key is actively stored and securely managed. Re-login from sidebar to update.</p>
            <div class="api-key-box">
              <code v-if="store.apiKeyStore">{{ store.apiKeyStore.substring(0, 15) }}...*****************</code>
              <code v-else>Authentication is completely missing.</code>
            </div>
          </div>

          <div class="settings-section">
            <h3>Pack servers <Info :size="14" color="#3b82f6" class="info-icon" /></h3>
            <p class="settings-desc" style="margin-bottom: 1rem;">Sign in with Discord to install modpacks from invite links and publish your own.</p>
            <div v-for="server in store.servers" :key="server.base" class="server-row">
              <div class="server-info">
                <span class="server-host">{{ hostOf(server.base) }}</span>
                <span class="server-user">
                  {{ server.user ? `${server.user.name}${server.user.role ? ` (${server.user.role})` : ""}` : "Not signed in" }}
                </span>
              </div>
              <button
                v-if="server.user?.role === 'owner'"
                class="secondary-action-btn"
                @click="store.serverAdminFor = server.base"
                :disabled="!!serverBusy[server.base]"
              >Manage server</button>
              <button
                v-if="server.signed_in"
                class="secondary-action-btn"
                @click="signOut(server.base)"
                :disabled="!!serverBusy[server.base]"
              >Sign out</button>
              <button v-else class="action-btn" @click="signIn(server.base)" :disabled="!!serverBusy[server.base]">
                {{ serverBusy[server.base] === "in" ? "Waiting for Discord..." : "Sign in" }}
              </button>
            </div>
            <button class="secondary-action-btn" style="margin-top: 0.75rem;" @click="acceptInvite()">Accept invite</button>
          </div>

          <div class="settings-section">
            <h3>Modal Background Appearance <Info :size="14" color="#3b82f6" class="info-icon" /></h3>
            <p class="settings-desc" style="margin-bottom: 1rem;">Toggle the cinematic gaussian blur effect when overlay menus are open.</p>
            <div class="settings-tabs" style="margin-bottom: 0;">
              <button class="tab-btn" :class="{ active: store.isBlurEnabled }" @click="toggleBlur(true)">Blur Enabled</button>
              <button class="tab-btn" :class="{ active: !store.isBlurEnabled }" @click="toggleBlur(false)">Blur Disabled</button>
            </div>
          </div>

          <div class="settings-section">
            <h3>Pack Use <Info :size="14" color="#3b82f6" class="info-icon" /></h3>
            <p class="settings-desc" style="margin-bottom: 1rem;">Tells your pack server when a pack was last downloaded or played. It stores the time for the pack, not who sent it.</p>
            <p v-if="packUseBlocked" class="settings-desc" style="margin-bottom: 1rem;">Dev builds never report pack use.</p>
            <div class="settings-tabs" style="margin-bottom: 0;">
              <button class="tab-btn" :class="{ active: reportPackUse && !packUseBlocked }" :disabled="packUseBlocked" @click="toggleReportPackUse(true)">Report pack use</button>
              <button class="tab-btn" :class="{ active: !reportPackUse || packUseBlocked }" :disabled="packUseBlocked" @click="toggleReportPackUse(false)">Don't report</button>
            </div>
          </div>
        </template>

        <template v-if="activeTab === 'Game'">
          <div class="settings-section col-span-full">
            <div class="field-group">
              <label>Game Installation Path <Info :size="14" class="info-icon" /></label>
              <p class="field-desc">Select the folder where the game is installed.</p>
              <div class="path-picker-row">
                <input type="text" v-model="pendingGamePath" placeholder="C:\Program Files (x86)\... or /home/..." class="path-input" />
                <div class="path-actions">
                  <button class="secondary-action-btn" @click="openGamePath" title="Open game folder">Open</button>
                  <button class="action-btn" @click="manualPickGame">Browse...</button>
                </div>
              </div>
            </div>


            <div class="field-group">
              <label>Steam Launch Options <Info :size="14" class="info-icon" /></label>
              <p class="field-desc">Arguments like `-dx12`, `-vulkan`, or `-windowed`.</p>
              <input type="text" v-model="pendingLaunchOptions" placeholder="-dx12 -vulkan etc..." class="path-input" />
            </div>

            <div class="field-group">
              <label>Check for Pack Updates When the Game Starts <Info :size="14" class="info-icon" /></label>
              <p class="field-desc">
                Starting Ready or Not from Steam opens the manager first, which offers to update the applied pack before the game loads.
                This changes the game's launch options in Steam and keeps your own. Turn it off before uninstalling the manager, or Steam cannot start the game.
              </p>
              <div class="settings-tabs" style="margin-bottom: 0;">
                <button class="tab-btn" :class="{ active: launchStatus?.enabled }" :disabled="launchBusy || !launchStatus || !!launchStatus.error" @click="setLaunchCheck(true)">Check on start</button>
                <button class="tab-btn" :class="{ active: launchStatus && !launchStatus.enabled }" :disabled="launchBusy || !launchStatus || !!launchStatus.error" @click="setLaunchCheck(false)">Don't check</button>
              </div>
              <p v-if="launchBusy" class="field-desc launch-status">Changing Steam's launch options...</p>
              <p v-else-if="launchStatus?.error" class="field-desc launch-status is-error">{{ launchStatus.error }}</p>
              <p v-else-if="launchStatus?.stale_path" class="field-desc launch-status is-warn">
                The manager moved since this was set.
                <button class="link-btn" @click="setLaunchCheck(true)">Fix the path</button>
              </p>
              <p v-else-if="launchStatus?.enabled" class="field-desc launch-status is-ok">On for Steam account {{ launchStatus.account }}</p>
              <p v-else-if="launchStatus?.other_account" class="field-desc launch-status is-warn">
                Set for Steam account {{ launchStatus.other_account }}, but the game belongs to {{ launchStatus.account }}.
                <button class="link-btn" @click="setLaunchCheck(true)">Apply to this account</button>
              </p>
              <label class="sub-label">When an update is found</label>
              <div class="settings-tabs" style="margin-bottom: 0;">
                <button class="tab-btn" :class="{ active: launchChoice === 'ask' }" @click="setLaunchChoice('ask')">Ask</button>
                <button class="tab-btn" :class="{ active: launchChoice === 'always' }" @click="setLaunchChoice('always')">Always update</button>
                <button class="tab-btn" :class="{ active: launchChoice === 'never' }" @click="setLaunchChoice('never')">Never ask</button>
              </div>
            </div>
            <div class="field-group">
              <label>Game Files <Info :size="14" class="info-icon" /></label>
              <p class="field-desc">
                Some mods place files in the game folder and back up any game file they replace.
                Restore all turns those mods off and puts every original back. Do this before removing the manager or its mods folder.
              </p>
              <div class="path-picker-row">
                <span class="field-desc" style="margin: 0;">
                  {{ backups ? (backups.files ? `${backups.files} game files backed up, ${formatSize(backups.bytes)}` : "No game files backed up") : "" }}
                </span>
                <button class="secondary-action-btn" @click="restoreAllGameFiles" :disabled="restoring">
                  {{ restoring ? "Restoring..." : "Restore all game files" }}
                </button>
              </div>
            </div>

            <div class="settings-footer">
              <button 
                class="save-btn" 
                @click="saveGameConfig" 
                :disabled="pendingGamePath === store.gamePathStore && pendingLaunchOptions === store.launchOptionsStore"
              >
                Save Configuration
              </button>
            </div>
          </div>
        </template>
      </div>
    </div>
  </div>
</template>

<style scoped>
.modal-overlay {
  position: fixed;
  top: 0;
  left: 0;
  right: 0;
  bottom: 0;
  background: rgba(0, 0, 0, 0.4);
  backdrop-filter: blur(8px);
  z-index: 1000;
  display: flex;
  justify-content: center;
  align-items: center;
}

.settings-modal {
  background: var(--bg-dark);
  border: 1px solid var(--border-light);
  border-radius: 12px;
  width: 750px;
  max-width: 90vw;
  max-height: 85vh;
  padding: 2.5rem;
  position: relative;
  box-shadow: 0 25px 50px -12px rgba(0, 0, 0, 1);
  display: flex;
  flex-direction: column;
}

.close-btn {
  position: absolute;
  top: 1rem;
  right: 1.5rem;
  background: transparent;
  border: none;
  color: var(--text-muted);
  font-size: 1.25rem;
  font-weight: 900;
  cursor: pointer;
  transition: color 0.2s;
}

.close-btn:hover {
  color: var(--accent-primary);
}

.modal-title {
  text-align: center;
  color: var(--accent-primary);
  margin-top: 0;
  margin-bottom: 2rem;
  font-size: 2rem;
  font-weight: 800;
}

.settings-tabs {
  display: flex;
  gap: 1rem;
  margin-bottom: 2rem;
}

.tab-btn {
  flex: 1;
  background: var(--bg-card);
  border: 1px solid var(--border-light);
  color: var(--text-muted);
  padding: 0.85rem;
  border-radius: 8px;
  font-size: 1rem;
  font-weight: 700;
  cursor: pointer;
  transition: all 0.2s;
}

.tab-btn:hover {
  border-color: var(--text-muted);
}

.tab-btn.active {
  background: transparent;
  color: var(--text-main);
  border-color: var(--accent-primary);
}

.settings-content {
  display: grid;
  grid-template-columns: 1fr 1fr;
  gap: 2.5rem;
  overflow-y: auto;
}

.col-span-full {
  grid-column: 1 / -1;
  background: var(--bg-card);
  padding: 1.5rem;
  border-radius: 12px;
  border: 1px solid var(--border-light);
}

.settings-section {
  display: flex;
  flex-direction: column;
}

.settings-section h3 {
  color: var(--text-main);
  font-size: 1.1rem;
  margin: 0 0 0.5rem 0;
}

.field-group {
  margin-bottom: 1.5rem;
  display: flex;
  flex-direction: column;
}

.field-group label {
  color: var(--text-main);
  font-size: 0.95rem;
  font-weight: 700;
  margin-bottom: 0.4rem;
  display: flex;
  align-items: center;
  gap: 0.5rem;
}

.field-desc {
  color: var(--text-muted);
  font-size: 0.8rem;
  margin-bottom: 0.75rem;
}

.grid-row {
  display: grid;
  grid-template-columns: 1fr 1fr;
  gap: 1.5rem;
}

.action-btn {
  background: var(--accent-primary);
  border: 1px solid var(--accent-primary);
  color: white;
  padding: 0.75rem 1.5rem;
  border-radius: 8px;
  cursor: pointer;
  font-weight: 700;
  transition: all 0.2s;
}

.action-btn:hover {
  background: var(--accent-hover);
  transform: translateY(-1px);
}

.secondary-action-btn {
  background: var(--bg-hover);
  border: 1px solid var(--border-light);
  color: var(--text-main);
  padding: 0.75rem 1.25rem;
  border-radius: 8px;
  cursor: pointer;
  font-weight: 600;
  transition: all 0.2s;
}

.secondary-action-btn:hover {
  background: var(--bg-card);
  border-color: var(--text-muted);
}

.sub-label {
  color: var(--text-main);
  font-size: 0.85rem;
  font-weight: 600;
  margin: 1rem 0 0.4rem;
}

.launch-status {
  margin: 0.6rem 0 0;
  font-weight: 600;
}

.launch-status.is-ok {
  color: #22c55e;
}

.link-warn,
.link-done {
  margin-top: 0.6rem;
  display: flex;
  flex-direction: column;
  gap: 0.5rem;
  align-items: flex-start;
}
.link-warn .settings-desc,
.link-done .settings-desc,
.move-progress .settings-desc {
  margin: 0;
}
.link-warn .settings-desc {
  color: #facc15;
}
.link-done .settings-desc {
  color: #22c55e;
}
.link-done.link-warn .settings-desc {
  color: #facc15;
}
.move-progress {
  margin-top: 0.6rem;
  display: flex;
  flex-direction: column;
  gap: 0.5rem;
  align-items: flex-start;
}
.move-track {
  width: 100%;
  height: 6px;
  border-radius: 3px;
  background: rgba(255, 255, 255, 0.12);
  overflow: hidden;
}
.move-fill {
  height: 100%;
  background: var(--accent-primary);
  transition: width 0.2s;
}
.link-actions {
  display: flex;
  align-items: center;
  gap: 0.6rem;
}

.launch-status.is-warn {
  color: #facc15;
}

.launch-status.is-error {
  color: #fb7185;
}

.link-btn {
  background: none;
  border: none;
  padding: 0;
  color: #3b82f6;
  font-weight: 600;
  cursor: pointer;
  text-decoration: underline;
}

.path-picker-row {
  display: flex;
  gap: 0.75rem;
  align-items: center;
}

.path-actions {
  display: flex;
  gap: 0.5rem;
}

.path-input {
  flex: 1;
  background: rgba(0,0,0,0.4);
  color: var(--text-main);
  border: 1px solid var(--border-light);
  border-radius: 8px;
  padding: 0.75rem 1rem;
  font-family: 'JetBrains Mono', monospace;
  font-size: 0.85rem;
  outline: none;
  transition: border-color 0.2s, background 0.2s;
}

.path-input:focus {
  border-color: var(--accent-primary);
  background: rgba(0,0,0,0.6);
}

.settings-footer {
  margin-top: 1rem;
  display: flex;
  justify-content: flex-end;
}

.save-btn {
  background: linear-gradient(135deg, var(--accent-primary) 0%, #b91c1c 100%);
  color: white;
  border: none;
  padding: 0.75rem 2.5rem;
  border-radius: 8px;
  font-weight: 800;
  font-size: 0.95rem;
  cursor: pointer;
  transition: all 0.2s;
  box-shadow: 0 4px 15px rgba(230, 29, 54, 0.3);
}

.save-btn:hover:not(:disabled) {
  transform: translateY(-2px);
  box-shadow: 0 6px 20px rgba(230, 29, 54, 0.4);
  filter: brightness(1.1);
}

.save-btn:disabled {
  opacity: 0.5;
  cursor: not-allowed;
  filter: grayscale(1);
  box-shadow: none;
}

.settings-desc {
  color: var(--text-muted);
  font-size: 0.9rem;
  line-height: 1.4;
  margin-top: 0;
  margin-bottom: 1.5rem;
}

.api-key-box {
  background: rgba(0,0,0,0.3);
  padding: 1rem;
  border: 1px solid var(--border-dark);
  border-radius: 8px;
  font-family: monospace;
  font-size: 0.85rem;
  color: var(--text-main);
  word-break: break-all;
}

h3 {
  display: flex;
  align-items: center;
  gap: 0.5rem;
}

.server-row {
  display: flex;
  gap: 0.75rem;
  align-items: center;
  margin-bottom: 0.75rem;
}

.server-info {
  flex: 1;
  display: flex;
  flex-direction: column;
  gap: 0.2rem;
  min-width: 0;
}

.server-host {
  color: var(--text-main);
  font-size: 0.9rem;
  font-weight: 600;
  word-break: break-all;
}

.server-user {
  color: var(--text-muted);
  font-size: 0.85rem;
  word-break: break-all;
}

.info-icon {
  color: var(--accent-primary);
  opacity: 0.8;
  cursor: help;
}

.tab-btn {
  display: flex;
  align-items: center;
  justify-content: center;
  gap: 0.5rem;
}
</style>
