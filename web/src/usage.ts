import { mount } from "svelte";
import "./app.css";
import Usage from "./pages/Usage.svelte";
import { pageData } from "./lib/data";
import type { UsageData } from "./lib/types/api";

mount(Usage, {
  target: document.getElementById("app")!,
  props: { data: pageData<UsageData>() },
});
