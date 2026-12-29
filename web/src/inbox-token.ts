import { mount } from "svelte";
import "./app.css";
import InboxToken from "./pages/InboxToken.svelte";
import { pageData } from "./lib/data";
import type { InboxTokenData } from "./lib/types/api";

mount(InboxToken, {
  target: document.getElementById("app")!,
  props: { data: pageData<InboxTokenData>() },
});
