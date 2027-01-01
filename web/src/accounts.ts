import { mount } from "svelte";
import "./app.css";
import Accounts from "./pages/Accounts.svelte";
import { pageData } from "./lib/data";
import type { AccountsData } from "./lib/types/api";

mount(Accounts, {
  target: document.getElementById("app")!,
  props: { data: pageData<AccountsData>() },
});
