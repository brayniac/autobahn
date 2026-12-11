// autobahn web UI charts (AB-158). Served from the binary at
// /static/charts.js under `script-src 'self'`.
//
// The data comes from `data-heatmaps` and `data-usage` attributes: the same
// JSON the /heatmaps.json, /usage.json and /p/KEY/usage.json endpoints
// serve. The CSP has no connect-src, so this script does not fetch.
//
// Every label reaches the page as text: the heatmaps are built with
// createElementNS and textContent, and Chart.js draws labels, legends and
// tooltips on a canvas. Nothing here assigns innerHTML.
//
// Colours come from the theme stylesheet's variables (web/src/theme.css,
// AB-172): a heatmap square has the class l0 to l4 and the theme fills it;
// the charts read --chart-* when they are drawn, and are drawn again with
// the new values when prefers-color-scheme changes.
(function () {
  "use strict";

  var DAY = 86400000;
  // Heatmap levels, empty first: the classes l0..l4, filled by the theme.
  var LEVELS = 5;
  var SVGNS = "http://www.w3.org/2000/svg";
  var MONTHS = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

  function el(tag, text) {
    var e = document.createElement(tag);
    if (text !== undefined) e.textContent = text;
    return e;
  }

  function svg(tag, attrs, text) {
    var e = document.createElementNS(SVGNS, tag);
    Object.keys(attrs).forEach(function (k) { e.setAttribute(k, String(attrs[k])); });
    if (text !== undefined) e.textContent = text;
    return e;
  }

  function parseDay(s) {
    return Date.UTC(+s.slice(0, 4), +s.slice(5, 7) - 1, +s.slice(8, 10));
  }

  function dayString(ms) {
    return new Date(ms).toISOString().slice(0, 10);
  }

  // Every day from `from` to `to` (YYYY-MM-DD), inclusive.
  function dayRange(from, to) {
    var out = [];
    for (var t = parseDay(from); t <= parseDay(to); t += DAY) out.push(dayString(t));
    return out;
  }

  function num(n) { return Number(n).toLocaleString("en-US"); }
  function usd(n) { return "$" + Number(n).toFixed(2); }

  function level(v, max) {
    if (!v || max <= 0) return 0;
    return Math.min(4, Math.max(1, Math.ceil((4 * v) / max)));
  }

  // A calendar heatmap: one column per week (Sunday first), one square per
  // day from data.from to data.to. `metric` picks the value from a day.
  function heatmap(data, metric, describe) {
    var byDay = {};
    data.days.forEach(function (d) { byDay[d.day] = d; });
    var from = parseDay(data.from);
    var to = parseDay(data.to);
    var start = from - new Date(from).getUTCDay() * DAY;
    var weeks = Math.floor((to - start) / DAY / 7) + 1;
    var cell = 10, gap = 2, left = 26, top = 14, step = cell + gap;
    var width = left + weeks * step + 16, height = top + 7 * step + 18;
    var max = 0, total = 0, active = 0;
    dayRange(data.from, data.to).forEach(function (s) {
      var v = byDay[s] ? metric(byDay[s]) : 0;
      if (v > max) max = v;
      total += v;
      if (v > 0) active += 1;
    });
    var root = svg("svg", { width: width, height: height, role: "img" });
    root.appendChild(svg("title", {}, describe.title + ": " + describe.fmt(total) +
      " over " + active + " active days"));
    ["Mon", "Wed", "Fri"].forEach(function (name, i) {
      root.appendChild(svg("text", { x: 0, y: top + (2 * i + 1) * step + cell - 1 }, name));
    });
    var lastMonth = -1;
    for (var t = from; t <= to; t += DAY) {
      var d = new Date(t);
      var col = Math.floor((t - start) / DAY / 7);
      var row = d.getUTCDay();
      // A month's label sits over the first week column that starts in it.
      if ((row === 0 || t === from) && d.getUTCMonth() !== lastMonth) {
        root.appendChild(svg("text", { x: left + col * step, y: 9 }, MONTHS[d.getUTCMonth()]));
        lastMonth = d.getUTCMonth();
      }
      var s = dayString(t);
      var v = byDay[s] ? metric(byDay[s]) : 0;
      var r = svg("rect", {
        x: left + col * step, y: top + row * step, width: cell, height: cell,
        rx: 2, "class": "l" + level(v, max)
      });
      r.appendChild(svg("title", {}, s + ": " + describe.fmt(v)));
      root.appendChild(r);
    }
    var ly = top + 7 * step + 6;
    root.appendChild(svg("text", { x: left, y: ly + cell - 1 }, "Less"));
    for (var i = 0; i < LEVELS; i++) {
      root.appendChild(svg("rect", { x: left + 26 + i * step, y: ly, width: cell, height: cell, rx: 2, "class": "l" + i }));
    }
    root.appendChild(svg("text", { x: left + 30 + LEVELS * step, y: ly + cell - 1 }, "More"));
    var box = el("div");
    box.appendChild(root);
    box.appendChild(el("div", describe.title + ": " + describe.fmt(total) + " in total, " +
      active + " active days" + (max > 0 ? ", busiest day " + describe.fmt(max) : "")));
    box.lastChild.className = "muted";
    return box;
  }

  function heatmaps(container) {
    var data = JSON.parse(container.getAttribute("data-heatmaps"));
    container.textContent = "";
    function panel(title, body) {
      var p = el("div");
      p.className = "heatmap";
      p.appendChild(el("h3", title));
      if (body) p.appendChild(body);
      container.appendChild(p);
      return p;
    }
    panel("Activity", heatmap(data, function (d) { return d.events; },
      { title: "Events", fmt: function (v) { return num(v) + " events"; } }));
    panel("Completed", heatmap(data, function (d) { return d.completed; },
      { title: "Tasks completed", fmt: function (v) { return num(v) + " completed"; } }));
    var spend = panel("Spend");
    var toggle = el("div");
    toggle.className = "toggle";
    var views = {
      cost: { label: "Notional cost", metric: function (d) { return d.cost_usd; },
        describe: { title: "Notional cost", fmt: usd } },
      tokens: { label: "Total tokens", metric: function (d) { return d.tokens; },
        describe: { title: "Tokens", fmt: function (v) { return num(v) + " tokens"; } } }
    };
    var buttons = {};
    var current = null;
    function show(name) {
      if (current) spend.removeChild(current);
      current = heatmap(data, views[name].metric, views[name].describe);
      spend.appendChild(current);
      Object.keys(buttons).forEach(function (k) {
        buttons[k].setAttribute("aria-pressed", k === name ? "true" : "false");
      });
    }
    Object.keys(views).forEach(function (name) {
      var b = el("button", views[name].label);
      b.type = "button";
      b.addEventListener("click", function () { show(name); });
      buttons[name] = b;
      toggle.appendChild(b);
    });
    spend.appendChild(toggle);
    show("cost");
  }

  // The theme's chart colours, read now, so a redraw after the colour
  // scheme changes picks up the other set.
  function palette() {
    var css = getComputedStyle(document.documentElement);
    var v = function (name) { return css.getPropertyValue(name).trim(); };
    return {
      attempts: v("--chart-attempts"),
      reviews: v("--chart-reviews"),
      lead: v("--chart-lead"),
      tokens: v("--chart-tokens"),
      text: v("--chart-text"),
      grid: v("--chart-grid")
    };
  }

  // Each chart is kept with a function from a palette to its Chart.js
  // config; on a colour scheme change every chart is destroyed and built
  // again from that function. Axis text and grid lines take the theme's
  // colours through Chart.defaults.
  var charts = [];

  function build(entry) {
    var p = palette();
    Chart.defaults.color = p.text;
    Chart.defaults.borderColor = p.grid;
    return new Chart(entry.canvas, entry.config(p));
  }

  function draw(canvas, config) {
    var entry = { canvas: canvas, config: config, chart: null };
    entry.chart = build(entry);
    charts.push(entry);
  }

  function redraw() {
    charts.forEach(function (e) {
      e.chart.destroy();
      e.chart = build(e);
    });
  }

  function usageCharts(root) {
    if (typeof Chart === "undefined") return;
    var r = JSON.parse(root.getAttribute("data-usage"));
    var base = { animation: false, maintainAspectRatio: false, responsive: true };
    var projects = root.querySelector("canvas[data-chart=projects]");
    if (projects && r.projects.length) {
      draw(projects, function (colours) { return {
        type: "bar",
        data: {
          labels: r.projects.map(function (p) { return p.key; }),
          datasets: [
            { label: "Worker attempts", data: r.projects.map(function (p) { return p.attempts.cost_usd; }), backgroundColor: colours.attempts },
            { label: "Reviews", data: r.projects.map(function (p) { return p.reviews.cost_usd; }), backgroundColor: colours.reviews },
            { label: "Lead sessions", data: r.projects.map(function (p) { return p.lead.cost_usd; }), backgroundColor: colours.lead }
          ]
        },
        options: Object.assign({}, base, {
          indexAxis: "y",
          scales: {
            x: { stacked: true, title: { display: true, text: "Notional cost (USD)" } },
            y: { stacked: true }
          }
        })
      }; });
    }
    var daily = root.querySelector("canvas[data-chart=daily]");
    if (daily) {
      var byDay = {};
      r.daily.forEach(function (d) { byDay[d.day] = d; });
      var days = dayRange(r.from, r.to);
      var pick = function (f) { return days.map(function (s) { return byDay[s] ? byDay[s][f] : 0; }); };
      draw(daily, function (colours) { return {
        data: {
          labels: days,
          datasets: [
            { type: "bar", label: "Worker attempts", data: pick("attempts_cost_usd"), backgroundColor: colours.attempts, stack: "cost", yAxisID: "cost" },
            { type: "bar", label: "Reviews", data: pick("reviews_cost_usd"), backgroundColor: colours.reviews, stack: "cost", yAxisID: "cost" },
            { type: "bar", label: "Lead sessions", data: pick("lead_cost_usd"), backgroundColor: colours.lead, stack: "cost", yAxisID: "cost" },
            { type: "line", label: "Total tokens", data: pick("tokens"), borderColor: colours.tokens, backgroundColor: colours.tokens, pointRadius: 0, borderWidth: 1.5, yAxisID: "tokens" }
          ]
        },
        options: Object.assign({}, base, {
          scales: {
            x: { stacked: true },
            cost: { type: "linear", position: "left", stacked: true, beginAtZero: true, title: { display: true, text: "Notional cost (USD)" } },
            tokens: { type: "linear", position: "right", beginAtZero: true, grid: { drawOnChartArea: false }, title: { display: true, text: "Tokens" } }
          }
        })
      }; });
    }
  }

  function start() {
    Array.prototype.forEach.call(document.querySelectorAll("[data-heatmaps]"), heatmaps);
    Array.prototype.forEach.call(document.querySelectorAll("[data-usage]"), usageCharts);
    if (charts.length && window.matchMedia) {
      var dark = window.matchMedia("(prefers-color-scheme: dark)");
      if (dark.addEventListener) dark.addEventListener("change", redraw);
    }
  }

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", start);
  } else {
    start();
  }
})();
