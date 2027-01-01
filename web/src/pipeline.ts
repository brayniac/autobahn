import { mount } from "svelte";
import "./app.css";
import Pipeline from "./pages/Pipeline.svelte";
import { pageData } from "./lib/data";
import type { FleetPipelineData } from "./lib/types/api";

mount(Pipeline, {
  target: document.getElementById("app")!,
  props: { data: pageData<FleetPipelineData>() },
});
