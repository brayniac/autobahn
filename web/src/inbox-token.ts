import { mount } from "svelte";
import "./app.css";
import InboxToken from "./pages/InboxToken.svelte";

mount(InboxToken, { target: document.getElementById("app")! });
