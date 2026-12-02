const assert = require("node:assert/strict");
const { readFileSync } = require("node:fs");
const { join } = require("node:path");
const test = require("node:test");
const vm = require("node:vm");

const page = readFileSync(join(__dirname, "../templates/classic/_base/views/user_list_page.html.liquid"), "utf8");
const script = page.match(/<script>([\s\S]*?)<\/script>/)[1];
function form(fetch) {
  return vm.runInNewContext(script + "\nuserForm()", { fetch, URLSearchParams });
}

test("next page uses the API's paging fields and search returns to page one", async () => {
  const users = Array.from({ length: 11 }, (_, i) => ({ id: i + 1 }));
  const state = form(async (url) => {
    const query = new URL(url, "http://localhost").searchParams;
    const page = Number(query.get("current_page"));
    const size = Number(query.get("page_size"));
    assert.ok(page > 0);
    assert.equal(size, 10);
    const rows = query.get("username") === "missing" ? [] : users;
    return { ok: true, json: async () => ({ data: rows.slice((page - 1) * size, page * size), total: rows.length }) };
  });
  await state.fetchData();
  assert.equal(state.users.length, 10);
  await state.nextPage();
  assert.equal(state.users[0].id, 11);
  state.searchUsername = "missing";
  await state.search();
  assert.equal(state.currentPage, 1);
  assert.equal(state.listState, "ready");
  assert.equal(state.users.length, 0);
});

test("retry succeeds and a slower previous request cannot replace it", async () => {
  let complete;
  let attempts = 0;
  const state = form(async () => {
    attempts++;
    if (attempts === 1) return new Promise((resolve) => { complete = resolve; });
    if (attempts === 2) return { ok: false, status: 503 };
    return { ok: true, json: async () => ({ data: [{ id: 11 }], total: 1 }) };
  });
  const pending = state.fetchData();
  assert.equal(state.listState, "loading");
  await state.search();
  assert.equal(state.listState, "error");
  await state.fetchData();
  complete({ ok: false, status: 500 });
  await pending;
  assert.equal(state.listState, "ready");
  assert.equal(state.users[0].id, 11);
});
