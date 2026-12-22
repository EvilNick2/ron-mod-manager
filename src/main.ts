import { createApp } from "vue";
import { invoke } from "@tauri-apps/api/core";
import App from "./App.vue";
import LaunchApp from "./LaunchApp.vue";
import "./theme.css";

// The main app opens prompt windows with ?launch=<id>. Steam starting the manager in front of the game
// gets the small launch window instead of the whole app.
const promptId = new URLSearchParams(location.search).get("launch");
if (promptId !== null) {
  createApp(LaunchApp, { requestId: Number(promptId) }).mount("#app");
} else {
  invoke<boolean>("is_launch_mode")
    .catch(() => false)
    .then((launch) => createApp(launch ? LaunchApp : App).mount("#app"));
}
