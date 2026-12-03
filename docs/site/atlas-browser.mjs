import assert from 'node:assert/strict';

export async function checkAtlas(browser, url, output) {
  const page = await browser.newPage({
    viewport: { width: 1440, height: 900 },
    reducedMotion: 'reduce',
    permissions: ['clipboard-read', 'clipboard-write'],
  });
  const errors = [];
  const externalRequests = [];
  page.on('pageerror', err => errors.push(err.message));
  page.on('console', msg => { if (msg.type() === 'error') errors.push(msg.text()); });
  page.on('request', req => {
    const reqUrl = req.url();
    if (!reqUrl.startsWith('http://127.0.0.1:') && !reqUrl.startsWith('http://localhost:') && !reqUrl.startsWith('data:')) {
      externalRequests.push(reqUrl);
    }
  });

  try {
    const response = await page.goto(new URL('atlas.html', url).href);
    assert.equal(response.status(), 200);
    assert.equal(await page.evaluate(() => getComputedStyle(document.documentElement).colorScheme), 'dark');

    // Verify 5 layers, 6 scenarios, and rendered SVG nodes/edges
    assert.equal(await page.locator('#atlas-lanes rect.lane-bg').count(), 5);
    assert.equal(await page.locator('#scenario-buttons button.role-btn').count(), 6);
    assert.ok(await page.locator('#atlas-nodes g.node-g').count() >= 20);
    assert.ok(await page.locator('#atlas-edges path.edge-path').count() >= 25);

    // WCAG AA >= 4.5:1 contrast check on all highlighted code tokens in the inspector
    const contrastFailures = await page.evaluate(() => {
      const rgb = s => s.match(/[\d.]+/g).map(Number);
      const lum = c => c.slice(0, 3)
        .map(v => v / 255)
        .map(v => v <= 0.04045 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4)
        .reduce((n, v, i) => n + v * [0.2126, 0.7152, 0.0722][i], 0);
      const failures = [];
      for (const token of document.querySelectorAll('pre.codebox span')) {
        if (!token.textContent.trim()) continue;
        const color = rgb(getComputedStyle(token).color);
        let parent = token, bg;
        while (parent) {
          const cand = rgb(getComputedStyle(parent).backgroundColor);
          if (cand.length === 3 || cand[3] === 1) { bg = cand; break; }
          parent = parent.parentElement;
        }
        if (!bg) throw Error('Atlas code block has no opaque background');
        const a = lum(color), b = lum(bg);
        const ratio = (Math.max(a, b) + 0.05) / (Math.min(a, b) + 0.05);
        if (ratio < 4.5) failures.push({ text: token.textContent, color, bg, ratio });
      }
      return failures;
    });
    assert.deepEqual(contrastFailures, [], 'Atlas code tokens must meet WCAG AA >= 4.5:1');

    // Interactive SVG node click updates inspector
    await page.locator('[data-node-id="ZenmetaGainmap"]').click();
    assert.ok((await page.locator('#inspector .insp-name').textContent()).includes('zenmeta::gainmap'));
    assert.ok((await page.locator('#inspector').textContent()).includes('ISO 21496-1'));

    // Scenario walkthrough click + step click highlights subgraph & loads target type
    await page.locator('[data-scenario="metadata-boundary"]').click();
    assert.equal(await page.locator('[data-scenario="metadata-boundary"]').getAttribute('aria-pressed'), 'true');
    assert.ok((await page.locator('#map-hint').textContent()).includes('Scenario active:'));
    await page.locator('[data-step-target="MetadataRewrite"]').click();
    assert.ok((await page.locator('#inspector .insp-name').textContent()).includes('metadata_rewrite'));

    // Focus & edge-mode toggles work cleanly
    await page.locator('#mode-focus').click();
    assert.equal(await page.locator('#mode-focus').getAttribute('aria-pressed'), 'true');
    await page.locator('#edge-mode').click();
    assert.equal(await page.locator('#edge-mode').textContent(), 'Edges: connected');
    await page.locator('#edge-mode').click();
    assert.equal(await page.locator('#edge-mode').textContent(), 'Edges: nesting');
    await page.locator('#edge-mode').click();
    assert.equal(await page.locator('#edge-mode').textContent(), 'Edges: all');
    await page.locator('#mode-all').click();
    assert.equal(await page.locator('#mode-all').getAttribute('aria-pressed'), 'true');

    // Search input + crate select + layer pill filter the directory
    const totalCards = await page.locator('#dir-grid .tcard').count();
    assert.ok(totalCards >= 25);
    await page.locator('#dir-q').fill('ISO 21496-1');
    const isoCards = await page.locator('#dir-grid .tcard').count();
    assert.ok(isoCards >= 1 && isoCards < totalCards);
    await page.locator('#dir-q').fill('');

    await page.selectOption('#dir-crate', 'zenmeta');
    assert.equal(await page.locator('#dir-grid .tcard').count(), 3);
    await page.selectOption('#dir-crate', '');

    await page.locator('[data-layer-pill="2"]').click();
    assert.equal(await page.locator('[data-layer-pill="2"]').getAttribute('aria-pressed'), 'true');
    const l2Cards = await page.locator('#dir-grid .tcard').count();
    assert.ok(l2Cards >= 4 && l2Cards < totalCards);
    await page.locator('[data-layer-pill="all"]').click();

    // Responsive check at 1440x900, 768x1024, 390x844 — 0 horizontal overflow
    for (const [width, height] of [[1440, 900], [768, 1024], [390, 844]]) {
      await page.setViewportSize({ width, height });
      const bounds = await page.evaluate(() => ({
        width: window.innerWidth,
        scroll: document.documentElement.scrollWidth,
      }));
      assert.ok(bounds.scroll <= bounds.width, `atlas.html overflows at ${width}x${height}: ${JSON.stringify(bounds)}`);
      if (output) await page.screenshot({ path: `${output}/atlas-${width}.png`, fullPage: true });
    }

    assert.deepEqual(externalRequests, [], `atlas.html made external network requests: ${JSON.stringify(externalRequests)}`);
    assert.deepEqual(errors, [], `atlas.html console/page errors: ${JSON.stringify(errors)}`);
    console.log('Atlas browser checks passed: 5 layers, 6 scenarios, dark scheme, WCAG AA contrast, SVG/search/filter interactions, 0 external requests, 390/768/1440px layouts.');
  } finally {
    await page.close();
  }
}
