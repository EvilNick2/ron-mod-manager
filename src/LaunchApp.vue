<script setup lang="ts">
import { invoke } from "@tauri-apps/api/core";
import { getCurrentWindow, LogicalSize } from "@tauri-apps/api/window";
import { onMounted, onUnmounted, ref } from "vue";
import LaunchPrompt from "./components/LaunchPrompt.vue";
import { startGamepadNav } from "./gamepad";

// Set when the main app opened this window, which then answers the waiting launch instead of starting the game
const props = defineProps<{ requestId?: number }>();

function play(changed: boolean) {
  const done = props.requestId === undefined
    ? invoke("launch_play")
    : invoke("launch_reply", { id: props.requestId, changed });
  done.catch((e) => console.error("Failed to start the game:", e));
}

// The window takes the height of what the prompt shows, so a short check is not a tall empty window
const WIDTH = 480;
const PADDING = 28 * 2;
const body = ref<HTMLElement | null>(null);
let observer: ResizeObserver | null = null;
let lastHeight = 0;

async function fit() {
  if (!body.value) return;
  const height = Math.min(720, Math.max(180, Math.ceil(body.value.offsetHeight) + PADDING));
  if (height === lastHeight) return;
  lastHeight = height;
  const win = getCurrentWindow();
  try {
    await win.setSize(new LogicalSize(WIDTH, height));
    await win.center();
  } catch (e) {
    console.warn("Could not fit the launch window:", e);
  }
}

let stopPad: (() => void) | undefined;

onMounted(() => {
  observer = new ResizeObserver(() => fit());
  if (body.value) {
    observer.observe(body.value);
    stopPad = startGamepadNav(body.value);
  }
});
onUnmounted(() => {
  observer?.disconnect();
  stopPad?.();
});
</script>

<template>
  <div class="launch-window">
    <div ref="body">
      <div class="brand">
        <span class="brand-title">RoN</span>
        <span class="brand-sub">Mod Manager</span>
      </div>
      <LaunchPrompt @done="play" />
    </div>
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
