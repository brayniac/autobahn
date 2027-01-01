import { mount } from "svelte";
import "./app.css";
import Leads from "./pages/Leads.svelte";
import { pageData } from "./lib/data";
import type { LeadsData } from "./lib/types/api";

mount(Leads, {
  target: document.getElementById("app")!,
  props: { data: pageData<LeadsData>() },
});
