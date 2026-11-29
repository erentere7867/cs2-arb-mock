const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const test = require("node:test");
const vm = require("node:vm");

class Element {
  constructor(tagName) {
    this.tagName = tagName;
    this.children = [];
  }
  append(child) {
    this.children.push(child);
  }
}

const context = vm.createContext({
  URL,
  AbortSignal,
  HTMLElement: Element,
  document: {
    createElement: name => new Element(name),
    querySelector: () => new Element("div"),
    querySelectorAll: () => [],
  },
  fetch: () => new Promise(() => {}),
});
vm.runInContext(fs.readFileSync(path.join(__dirname, "src/dashboard.js"), "utf8"), context);
const { marketplaceUrl, safeMarketUrl, itemLink, linkItemRows, decisionRows, replaceGrid } = context;

test("prefers supported external listing IDs, never synthetic IDs", () => {
  assert.equal(marketplaceUrl("cs2", "CsFloat", "Redline", "csfloat:123456789"),
    "https://csfloat.com/item/123456789");
  const offer = "8651836f-8df6-4430-9d92-107334869e51";
  assert.equal(marketplaceUrl("rust", "DMarket", "Alien Red", "dmarket:" + offer),
    "https://dmarket.com/ingame-items/item-list/rust-skins?userOfferId=" + offer);
  assert.equal(marketplaceUrl("cs2", "CSFloat", "Redline", "csfloat:123/abc"),
    "https://csfloat.com/search?market_hash_name=Redline");
  assert.equal(marketplaceUrl("cs2", "CSFloat", "Redline", "quote-1"),
    "https://csfloat.com/search?market_hash_name=Redline");
});

test("builds per-game item searches and Steam fallback URLs", () => {
  const item = "AK-47 | Redline (Field-Tested)";
  const encoded = "AK-47%20%7C%20Redline%20(Field-Tested)";
  assert.equal(marketplaceUrl("cs2", "DMarket", item),
    "https://dmarket.com/ingame-items/item-list/csgo-skins?title=" + encoded);
  assert.equal(marketplaceUrl("cs2", "Skinport", item), "https://skinport.com/item/ak-47-redline-field-tested");
  assert.equal(marketplaceUrl("rust", "Skinport", "Alien Red"), "https://skinport.com/rust/item/alien-red");
  assert.equal(marketplaceUrl("cs2", "Waxpeer", item), "https://waxpeer.com/ak-47-redline-field-tested/item");
  assert.equal(marketplaceUrl("rust", "Waxpeer", "Alien Red"), "https://waxpeer.com/rust/alien-red/item");
  assert.equal(marketplaceUrl("cs2", "other", item), "https://steamcommunity.com/market/listings/730/" + encoded);
  assert.equal(marketplaceUrl("rust", "CSFloat", "Alien Red"), "https://steamcommunity.com/market/listings/252490/Alien%20Red");
});

test("builds Skinport item slugs and falls back for unverified spellings", () => {
  assert.equal(marketplaceUrl("cs2", "Skinport", "StatTrak™ M4A1-S | Chantico's Fire (Field-Tested)"),
    "https://skinport.com/item/stattrak-m4a1-s-chantico-s-fire-field-tested");
  assert.equal(marketplaceUrl("cs2", "Skinport", "Café"),
    "https://steamcommunity.com/market/listings/730/Caf%C3%A9");
});

test("combines new decisions with status and legacy decisions without one", () => {
  const headers = ["Action", "Platform", "Item", "Listing ID"];
  const rows = decisionRows({ item_decisions: [
    { headers: [...headers, "Status"], rows: [["Buy", "CSFloat", "Redline", "csfloat:1", "Filled"]] },
    { headers, rows: [["Bid", "DMarket", "Alien Red", ""]] },
  ] });
  assert.deepEqual(Array.from(rows, row => Array.from(row)), [
    ["Buy", "CSFloat", "Redline", "Filled", "csfloat:1"],
    ["Bid", "DMarket", "Alien Red", "", ""],
  ]);
});

test("keeps keyboard focus on the same decision after replacing the grid", () => {
  function link(status) {
    return {
      href: "https://csfloat.com/search?market_hash_name=Redline",
      closest: selector => selector === "tr"
        ? { textContent: "BuyCSFloatRedline" + status }
        : { firstElementChild: { textContent: "Mock item decisions" } },
      matches: selector => selector === "a",
      focus({ preventScroll }) {
        assert.equal(preventScroll, true);
        context.document.activeElement = this;
      },
    };
  }
  const focused = link("Rejected");
  const newFilled = link("Filled");
  const newRejected = link("Rejected");
  context.document.activeElement = focused;
  const oldGrid = {
    contains: node => node === focused,
    querySelectorAll: () => [focused],
    remove() { context.document.activeElement = null; },
  };
  const newGrid = { querySelectorAll: () => [newFilled, newRejected] };
  const container = { querySelector: () => oldGrid, prepend: node => assert.equal(node, newGrid) };
  replaceGrid(container, newGrid);
  assert.equal(context.document.activeElement, newRejected);
});

test("rejects non-web URLs, unapproved hosts and disguised destinations", () => {
  assert.equal(safeMarketUrl("http://skinport.com/market"), "http://skinport.com/market");
  for (const url of [
    "javascript:alert(1)", "ftp://csfloat.com/item/1", "//csfloat.com",
    "https://csfloat.com.evil.example/", "https://csfloat.com@evil.example/",
    "https://evil.example@csfloat.com/", "https://csfloat.com:1234/",
  ]) {
    assert.equal(safeMarketUrl(url), null, url);
  }
});

test("renders markup-like item names as literal text and supports legacy report rows", () => {
  const name = '<img src=x onerror="alert(1)"> & | # /';
  const link = itemLink("cs2", "CSFloat", name);
  assert.equal(link.tagName, "a");
  assert.equal(link.textContent, name);
  assert.equal(link.innerHTML, undefined);
  assert.equal(link.target, "_blank");
  assert.equal(link.rel, "noopener noreferrer");
  const url = new URL(link.href);
  assert.equal(url.hostname, "csfloat.com");
  assert.equal(url.searchParams.get("market_hash_name"), name);
  assert.equal(url.hash, "");

  const [[trade]] = linkItemRows("cs2", ["Item", "Buy", "Sell"], [["Redline", "Skinport", "CsFloat"]]);
  assert.equal(trade.href, "https://skinport.com/item/redline");
  const [[, bid]] = linkItemRows("rust", ["Platform", "Item", "Bid"], [["Waxpeer", "Alien Red", "$9"]]);
  assert.equal(bid.href, "https://waxpeer.com/rust/alien-red/item");
});
