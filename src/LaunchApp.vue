<script setup lang="ts">
import { invoke } from "@tauri-apps/api/core";
import LaunchPrompt from "./components/LaunchPrompt.vue";

// Set when the main app opened this window, which then answers the waiting launch instead of starting the game
const props = defineProps<{ requestId?: number }>();

function play(changed: boolean) {
  const done = props.requestId === undefined
    ? invoke("launch_play")
    : invoke("launch_reply", { id: props.requestId, changed });
  done.catch((e) => console.error("Failed to start the game:", e));
}
</script>

<template>
  <div class="launch-window">
    <div class="brand">
      <span class="brand-title">RoN</span>
      <span class="brand-sub">Mod Manager</span>
    </div>
    <LaunchPrompt @done="play" />
  </div>
</template>

<style scoped>
.launch-window {
  box-sizing: border-box;
  height: 100vh;
  padding: 1.75rem;
  background: var(--bg-dark);
  overflow-y: auto;
}

.brand {
  display: flex;
  align-items: baseline;
  gap: 0.5rem;
  margin-bottom: 1.5rem;
}

.brand-title {
  font-size: 1.4rem;
  font-weight: 900;
  letter-spacing: 2px;
  color: #fff;
}

.brand-sub {
  font-size: 0.7rem;
  font-weight: 700;
  color: var(--accent-primary);
  text-transform: uppercase;
  letter-spacing: 1.5px;
}
</style>
