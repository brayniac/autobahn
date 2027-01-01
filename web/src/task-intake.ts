// Accept and Decline on a proposed task's own page, `/t/{reference}`
// (AB-5906). That page is rendered by askama
// (crates/autobahn-server/templates/web/task.html); the server puts
// `<div id="intake-app" data-task=... data-updated-at=...>` on it, and links
// this script, only for a signed-in owner whose actor may accept. The
// script mounts the inbox's controls there. build.rs finds this entry's
// built name, as it does the theme's.
import { mount } from "svelte";
import IntakeControls from "./lib/IntakeControls.svelte";

const target = document.getElementById("intake-app");
if (target !== null) {
  mount(IntakeControls, {
    target,
    props: {
      reference: target.dataset.task ?? "",
      updatedAt: target.dataset.updatedAt ?? "",
    },
  });
}
