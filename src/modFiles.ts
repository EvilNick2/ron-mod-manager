// Matches api::NexusFile
export interface NexusFile {
  file_id: number;
  name: string;
  version: string | null;
  category: string | null;
  file_name: string;
  uploaded_timestamp: number;
}

// The file's own name, without the mod's name in front: "Better Vests Remastered ATAK" reads "ATAK"
export function variantName(modName: string, file: NexusFile): string {
  if (file.name.toLowerCase().startsWith(modName.toLowerCase())) {
    const rest = file.name.slice(modName.length).replace(/^[\s\-:(]+/, "").replace(/\)$/, "").trim();
    if (rest) return rest;
  }
  return file.name;
}

// "ATAK v8", or just "v1.0" when the file is named after the mod
export function fileLabel(mod: { name: string; installed_file?: NexusFile | null }): string {
  const file = mod.installed_file;
  if (!file) return "";
  const variant = variantName(mod.name, file);
  const version = file.version ? `v${file.version.replace(/^[vV]/, "")}` : "";
  return [variant === file.name && variant === mod.name ? "" : variant, version].filter(Boolean).join(" ");
}

// Matches vfs::AddonInfo
export interface AddonInfo {
  filename: string;
  enabled: boolean;
  file?: NexusFile | null;
}

type FileMod = { is_online?: boolean; nexus_mod_id?: number | null; installed_file?: NexusFile | null; addons?: AddonInfo[] };

// What of an installed Nexus mod has no file recorded, empty when nothing
export function missingFileNote(mod: FileMod): string {
  if (mod.is_online || !mod.nexus_mod_id) return "";
  const addons = (mod.addons ?? []).filter((a) => !a.file).length;
  const parts = [
    mod.installed_file ? "" : "Installed file unknown.",
    addons === 0 ? "" : addons === 1 ? "An addon's file is unknown." : `${addons} addons' files are unknown.`,
  ].filter(Boolean);
  return parts.length ? `${parts.join(" ")} Select the mod to set it.` : "";
}

export function fileMissing(mod: FileMod): boolean {
  return missingFileNote(mod) !== "";
}

// A file picker option: "ATAK v8"
export function fileChoiceLabel(modName: string, file: NexusFile): string {
  return `${variantName(modName, file)}${file.version ? ` v${file.version.replace(/^[vV]/, "")}` : ""}`;
}

function choiceGroup(file: NexusFile): string {
  switch (file.category) {
    case "MAIN": return "Main files";
    case "OPTIONAL": return "Optional files";
    case "OLD_VERSION":
    case "ARCHIVED": return "Old files";
    default: return "Other files";
  }
}

// Picker files under their kind, groups in the order the backend sorted them
export function groupFiles(files: NexusFile[]): { label: string; files: NexusFile[] }[] {
  const groups = new Map<string, NexusFile[]>();
  for (const f of files) {
    const label = choiceGroup(f);
    groups.set(label, [...(groups.get(label) ?? []), f]);
  }
  return [...groups].map(([label, files]) => ({ label, files }));
}

// "pakchunk9999-Mods_wound_P.pak" reads "wound". The game's pak naming carries nothing to tell addons apart.
export function addonDisplayName(filename: string): string {
  const name = filename
    .replace(/\.pak$/i, "")
    .replace(/^pakchunk\d+-/i, "")
    .replace(/^Mods_/i, "")
    .replace(/_P$/i, "")
    .replace(/_/g, " ")
    .trim();
  return name || filename;
}

// "No Patches v4" for an addon file named after its mod
export function addonFileLabel(modName: string, file: NexusFile): string {
  return fileLabel({ name: modName, installed_file: file }) || file.name;
}

// "old version" for OLD_VERSION, nothing for MAIN since that is what most files are
export function categoryNote(file: NexusFile): string {
  if (!file.category || file.category === "MAIN") return "";
  return file.category.toLowerCase().replace(/_/g, " ");
}

// How a copy of a mod is named in a replace question
export function copyLabel(mod: { name: string; version?: string; installed_file?: NexusFile | null }): string {
  return fileLabel(mod) || mod.version || "the current copy";
}

// Loose game files with no rules, so they never reach the game
export function needsSetup(mod: any): boolean {
  return !!mod?.loose_count && !mod?.deploy?.length;
}

// Turning it on would place nothing, so toggle_mod refuses it
export function placesNothing(mod: any): boolean {
  return !mod?.pak_count && !mod?.addons?.length && (needsSetup(mod) || !mod?.loose_count);
}
