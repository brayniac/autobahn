import { mount } from "svelte";
import "./app.css";
import Doc from "./pages/Doc.svelte";
import { pageData } from "./lib/data";
import type { DocData } from "./lib/types/api";

mount(Doc, {
  target: document.getElementById("app")!,
  props: { data: pageData<DocData>() },
});
