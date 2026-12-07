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

// An installed Nexus mod whose file was never recorded, so it can still be set
export function fileMissing(mod: { is_online?: boolean; nexus_mod_id?: number | null; installed_file?: NexusFile | null }): boolean {
  return !mod.is_online && !!mod.nexus_mod_id && !mod.installed_file;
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
