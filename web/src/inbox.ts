import { mount } from "svelte";
import "./app.css";
import Inbox from "./pages/Inbox.svelte";
import { pageData } from "./lib/data";
import type { InboxData } from "./lib/types/api";

mount(Inbox, {
  target: document.getElementById("app")!,
  props: { data: pageData<InboxData>() },
});
