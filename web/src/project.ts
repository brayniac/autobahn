import { mount } from "svelte";
import "./app.css";
import Project from "./pages/Project.svelte";
import { pageData } from "./lib/data";
import type { ProjectData } from "./lib/types/api";

mount(Project, {
  target: document.getElementById("app")!,
  props: { data: pageData<ProjectData>() },
});
