#!/usr/bin/env node
/**
 * Regression test for check-links.mjs (#1026).
 *
 * Builds a tiny `dist` in a temp directory and runs the checker against it, once
 * with the root base and once with a versioned base, so the off-base rule is
 * proven identical on both. No Astro build needed.
 *
 *     node --test scripts/test-check-links.mjs
 */

import { test } from 'node:test'
import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { mkdtempSync, mkdirSync, writeFileSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join, dirname } from 'node:path'
import { fileURLToPath } from 'node:url'

const CHECKER = join(dirname(fileURLToPath(import.meta.url)), 'check-links.mjs')

const BASES = ['/liminis-context-graph', '/liminis-context-graph/v0.0.0-baseurl-check']

/** Write `pages` ({ 'configuration/index.html': '<html>' }) to a scratch dist and check it. */
function check(base, pages) {
  const dist = mkdtempSync(join(tmpdir(), 'check-links-'))
  try {
    for (const [rel, html] of Object.entries(pages)) {
      const file = join(dist, rel)
      mkdirSync(dirname(file), { recursive: true })
      writeFileSync(file, html)
    }
    const run = spawnSync(process.execPath, [CHECKER, dist], {
      env: { ...process.env, DOCS_BASE: base },
      encoding: 'utf8',
    })
    return { status: run.status, out: run.stdout + run.stderr }
  } finally {
    rmSync(dist, { recursive: true, force: true })
  }
}

const page = (body) => `<html><body>${body}</body></html>`
const target = { 'ontology/index.html': page('') }

for (const base of BASES) {
  const label = `[base ${base}]`

  test(`${label} in-base relative and root-relative links pass`, () => {
    const r = check(base, {
      ...target,
      'configuration/index.html': page(
        `<a href="../ontology/">a</a><a href="${base}/ontology/#frag">b</a><a href="https://example.com/x">c</a>`,
      ),
    })
    assert.equal(r.status, 0, r.out)
  })

  test(`${label} relative link escaping the base fails, naming page and link`, () => {
    // Depth of the page below the base decides how many `../` it takes to leave it.
    const r = check(base, {
      ...target,
      'configuration/index.html': page(`<a href="../../native/local-inference/README/">x</a>`),
    })
    assert.equal(r.status, 1, r.out)
    assert.match(r.out, /configuration\/index\.html -> \.\.\/\.\.\/native\/local-inference\/README\//)
  })

  test(`${label} root-relative link outside the base fails`, () => {
    const r = check(base, {
      ...target,
      'configuration/index.html': page(`<a href="/native/local-inference/README/">x</a>`),
    })
    assert.equal(r.status, 1, r.out)
  })

  test(`${label} off-base link carrying a fragment still fails`, () => {
    const r = check(base, {
      ...target,
      'configuration/index.html': page(`<a href="../../native/x/README/#section">x</a>`),
    })
    assert.equal(r.status, 1, r.out)
    assert.match(r.out, /#section/)
  })

  test(`${label} off-base image src fails`, () => {
    const r = check(base, {
      ...target,
      'configuration/index.html': page(`<img src="../../assets/x.png">`),
    })
    assert.equal(r.status, 1, r.out)
  })

  test(`${label} off-base srcset candidate fails`, () => {
    const r = check(base, {
      ...target,
      'configuration/index.html': page(`<img srcset="../../assets/x.svg 2x">`),
    })
    assert.equal(r.status, 1, r.out)
  })

  test(`${label} missing in-base page still fails`, () => {
    const r = check(base, {
      ...target,
      'configuration/index.html': page(`<a href="../history/x/">x</a>`),
    })
    assert.equal(r.status, 1, r.out)
  })
}
