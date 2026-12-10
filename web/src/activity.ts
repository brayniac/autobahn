import { mount } from "svelte";
import "./app.css";
import Activity from "./pages/Activity.svelte";
import { pageData } from "./lib/data";
import type { ActivityData } from "./lib/types/api";

mount(Activity, {
  target: document.getElementById("app")!,
  props: { data: pageData<ActivityData>() },
});
