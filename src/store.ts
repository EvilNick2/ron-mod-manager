import { reactive, watch } from 'vue';

export interface PackManifest {
  pack_id: string;
  name: string;
  version: string | null;
  mod_ids: string[];
  imported_at: number;
  source?: {
    kind: string;
    server?: string;
    folder_id?: string;
    resource_key?: string;
    invite?: string;
    uploader?: string;
  };
  installed_hashes?: Record<string, { hash: string; files: Record<string, string> }>;
  published?: { server: string | null; dirty: boolean };
  upstream?: { pack_id: string; source?: { kind: string; server?: string }; version?: string | null };
}

// A fork compared with its source, from fork_sync_status
export interface ForkStatus {
  pack_id: string;
  source_version: string | null;
  changes: number;
  needs_you: number;
}

export interface ModState {
  name: string;
  version: string | null;
  hash: string;
  nexus_mod_id: number | null;
}

export type SyncKind = "take_source" | "add" | "offer_remove" | "stays_removed" | "conflict";
export type SyncChoice = "take" | "keep";

export interface SyncItem {
  mod_id: string;
  name: string;
  kind: SyncKind;
  default_choice: SyncChoice;
  source: ModState | null;
  fork: ModState | null;
  // Your mods that place some of the same game files, matches loose::Clash
  clashes: { name: string; files: number }[];
}

/** "Clashes with A and B. Only one can be on at a time.", or "" */
export function clashText(item: SyncItem): string {
  const names = item.clashes.map((c) => c.name);
  if (!names.length) return "";
  const list = names.length === 1 ? names[0] : names.slice(0, -1).join(", ") + " and " + names[names.length - 1];
  return `Clashes with ${list}. Only one can be on at a time.`;
}

export interface ModDetail {
  version: string | null;
  file: string | null;
  addons: string[];
  loose_files: number | null;
  changed: number | null;
}

export interface SyncPreview {
  source_name: string;
  source_version: string | null;
  forked_version: string | null;
  updates_source: boolean;
  items: SyncItem[];
  left_alone: { mod_id: string; name: string; kind: "yours" | "same"; source: ModState | null; fork: ModState | null }[];
  compare: Record<string, { fork: ModDetail; source: ModDetail }>;
}

export interface ServerUser {
  id: string;
  name: string;
  role: string | null;
}

export interface ServerStatus {
  base: string;
  signed_in: boolean;
  user: ServerUser | null;
}

export interface PackRef {
  pack_id: string;
  name: string;
  version: string | null;
}

export interface PackProgress {
  pack_id: string;
  stage: string;
  done: number;
  total: number;
  file: string | null;
  bytes_done: number;
  bytes_total: number;
  overall_done: number;
  overall_total: number;
  wait_secs: number;
}

export interface ModRef {
  key: string;
  nexus_mod_id: number | null;
  name: string;
  version: string | null;
}

export interface UpdateCheck {
  pack_id: string;
  status: "current" | "available" | "error" | "unsupported";
  installed_version: string | null;
  remote_version: string | null;
  added: ModRef[];
  changed: ModRef[];
  removed: ModRef[];
  download_bytes: number;
  error: string | null;
  remote_publisher: string | null;
}

export interface CloseBlocked {
  dirty: PackRef[];
  uploading: PackRef[];
  downloading: PackRef[];
  exporting: PackRef[];
}

export interface DialogRequest {
  id: number;
  kind: "alert" | "confirm" | "prompt" | "copy" | "choice";
  title: string;
  message: string;
  value: string;
  confirmLabel: string;
  cancelLabel: string;
  danger: boolean;
  validate?: (v: string) => string | null;
  choices?: { label: string; value: string }[];
  resolve: (result: boolean | string | null) => void;
}

export interface PackChangelogRequest {
  packId: string;
  mode: "history" | "update";
  // The size and counts line shown above the list in update mode
  summary: string;
  resolve: (update: boolean) => void;
}

export const store = reactive({
  apiKeyStore: "",
  currentMode: "Installed",
  gamePathStore: "",
  gameAppIdStore: 1144200,
  gameDomainStore: "readyornot",
  launchOptionsStore: "",
  modStoragePathStore: "",
  defaultModStoragePath: "",
  isSettingsOpen: false,
  isBlurEnabled: true,
  activeDeploymentFilter: "All" as "All" | "Enabled" | "Disabled",
  activePresetName: "" as string,
  selectedMod: null as any,
  selectedPack: null as string | null,
  mods: [] as any[],
  onlineMods: [] as any[],
  isFetchingOnline: false,
  onlinePageOffset: 0,
  hasMoreOnlineMods: true,
  isUpdateModalOpen: false,
  updateInfo: null as null | {
    currentVersion?: string;
    version?: string;
    date?: string;
    body?: string;
  },
  isUpdatingApp: false,
  updateProgress: null as null | number,
  updateError: "" as string,

  presets: {} as Record<string, string[]>,
  packs: [] as PackManifest[],
  installingModPath: null as string | null,
  awaitingDropForId: null as string | null,
  postInstallModId: null as string | null,

  servers: [] as ServerStatus[],
  packAccessFor: null as string | null,
  serverAdminFor: null as string | null,
  packProgress: {} as Record<string, PackProgress>,
  inFlight: {} as Record<string, true>,
  opNames: {} as Record<string, string>,
  progressHidden: {} as Record<string, true>,
  cancelling: {} as Record<string, true>,
  dialogs: [] as DialogRequest[],
  packUpdates: {} as Record<string, UpdateCheck>,
  forkSync: {} as Record<string, ForkStatus>,
  // The fork whose sync preview is open
  forkSyncFor: null as string | null,
  packChangelog: null as PackChangelogRequest | null,
  closeBlocked: null as CloseBlocked | null
});

// The right panel shows one thing at a time, a mod or a pack
watch(() => store.selectedPack, (id) => {
  if (id) store.selectedMod = null;
}, { flush: "sync" });
watch(() => store.selectedMod, (mod) => {
  if (mod) store.selectedPack = null;
}, { flush: "sync" });
