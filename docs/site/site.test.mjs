import test from 'node:test';
import assert from 'node:assert/strict';
import { readFile, stat } from 'node:fs/promises';
import { lanes } from './content.mjs';
import { migrations } from './migration-data.mjs';
import { improvements } from './improvements.mjs';
import { ATLAS_LAYERS, ATLAS_SCENARIOS, ATLAS_TYPES } from './atlas.mjs';
const root=new URL('../_site/',import.meta.url);
const html=await readFile(new URL('journeys.html',root),'utf8');
test('all chapter anchors, diagrams, and Rust examples survive the build',()=>{
  const ids=[...html.matchAll(/\bid="([^"]+)"/g)].map(m=>m[1]);
  assert.equal(new Set(ids).size,ids.length,'duplicate IDs break navigation and accessible SVG titles');
  assert.equal(lanes.length,3);
  for(const lane of lanes) for(let i=0;i<lane.steps.length;i++) {
    const id=`${lane.id}-${i+1}`;
    assert.ok(ids.includes(id));assert.ok(ids.includes(`${id}-title`));
    if(lane.steps[i].snippet) assert.ok(ids.includes(`${id}-code`));
  }
  for(const [,anchor] of html.matchAll(/href="#([^"]+)"/g)) assert.ok(ids.includes(anchor),anchor);
  assert.equal((html.match(/class="chapter /g)||[]).length,15);
  assert.ok(!html.includes('BUILD_SHA'));assert.ok(!html.includes('<!-- JOURNEYS -->'));
  assert.ok(!html.includes('<!-- POLICY -->'));
  assert.ok(html.includes('data-api="policyResolver"'));
  // Grammar highlighting can split the type into several colored spans.
  assert.ok(html.replace(/<\/?span\b[^>]*>/g, '').includes('At&lt;Self::Error&gt;'));
  assert.ok(html.includes('data-example="policy_default"'));
  assert.ok(html.includes('data-example="policy_custom"'));
  for(const name of ['jpeg_rewrite','jpeg_icc_refusal','jpeg_icc_admission']) assert.ok(html.includes(`data-example="${name}"`));
  assert.ok(html.includes('data-api="policyGate"'));
  assert.ok(html.includes('policy-discovery-title'));
});
test('deployment only needs local allowlisted assets',async()=>{
  for(const [,url] of html.matchAll(/(?:href|src)="([^"]+)"/g)) {
    if(url.startsWith('#')||url.startsWith('https://')||url==='data:,') continue;
    assert.ok(!url.includes('..'),url);
    assert.ok((await stat(new URL(url,root))).isFile(),url);
  }
  const script=await readFile(new URL('app.mjs',root),'utf8');
  assert.ok(!script.includes('eval('));assert.ok(!script.includes('innerHTML'));
});
test('lab uses the exact committed matrix, with no invented timing interpolation',async()=>{
  const csv=await readFile(new URL('transport.csv',root),'utf8');
  const committed=await readFile(new URL('../../benchmarks/io_transport_model_2026-10-25.csv',import.meta.url),'utf8');
  assert.equal(csv,committed);
  const rows=csv.trim().split('\n').slice(1).map(l=>l.split(','));
  assert.equal(rows.length,32);
  assert.equal(new Set(rows.map(r=>r.slice(0,4).join(','))).size,32);
  assert.ok(rows.some(r=>r.join(',')==='budgeted,160,0,8,650.48576,131072,0,2'));
});

test('unlisted migration map separates release states and deploys with the guide',async()=>{
  const page=await readFile(new URL('migration.html',root),'utf8');
  assert.ok(!/href="[^"\n]*migration\.html/.test(html),'migration page must stay out of guide navigation');
  assert.match(page,/<meta name="robots" content="noindex, nofollow">/);
  const ids=[...page.matchAll(/\bid="([^"]+)"/g)].map(m=>m[1]);
  assert.equal(new Set(ids).size,ids.length);
  for(const migration of migrations) {
    assert.ok(ids.includes(migration.id));
    await stat(new URL(`../../${migration.source}`,import.meta.url));
  }
  for(const stage of ['released','current','proposed']) {
    assert.equal((page.match(new RegExp(`data-stage="${stage}"`,'g'))||[]).length,migrations.length);
  }
  for(const [,url] of page.matchAll(/(?:href|src)="([^"]+)"/g)) {
    if(url.startsWith('#')){assert.ok(ids.includes(url.slice(1)),url);continue;}
    if(url.startsWith('https://')||url==='data:,')continue;
    assert.ok(!url.includes('..'),url);
    assert.ok((await stat(new URL(url,root))).isFile(),url);
  }
  const baseline=JSON.parse(await readFile(new URL('migration-baseline.json',root),'utf8'));
  assert.equal(baseline.packages[0].version,'0.1.26');
  assert.ok(page.includes('prototype::PolicyResolver (private)'));
  assert.ok(page.includes('data-example="convert_display"'));
  assert.ok(page.includes('data-example="convert_framebuffer"'));
});

test('checked API page links executable examples and actual signatures for each role',async()=>{
  const page=await readFile(new URL('ideal.html',root),'utf8');
  assert.ok(html.includes('href="ideal.html"'));
  const ids=[...page.matchAll(/\bid="([^"]+)"/g)].map(m=>m[1]);
  assert.equal(new Set(ids).size,ids.length);
  for(const role of ['consumer','adapter','implementor','target'])assert.ok(ids.includes(role));
  for(const [,url] of page.matchAll(/(?:href|src)="([^"]+)"/g)) {
    if(url.startsWith('#')){assert.ok(ids.includes(url.slice(1)),url);continue;}
    if(url.startsWith('https://')||url==='data:,')continue;
    assert.ok(!url.includes('..'),url);
    assert.ok((await stat(new URL(url,root))).isFile(),url);
  }
  assert.ok(page.includes('docs/examples/checked_operations.rs'));
  assert.ok(page.includes('perf/jpeg-policy-validation/src/checked_examples.rs'));
  assert.ok(page.includes('data-api="operationResolver"'));
  assert.ok(page.includes('data-api="operationControl"'));
  assert.ok(page.includes('qualification gaps'));
  assert.ok(!page.includes('prototype::PolicyResolver'));
  assert.ok(page.includes('data-example="checked_resolution"'));
  assert.ok(page.includes('data-example="checked_video_storage"'));
  assert.ok(html.includes('ideal.html#changes'));
  assert.ok(page.includes('data-api="outputPlan"'));
  assert.ok(page.includes('data-api="ycbcrPlan"'));
  const ycbcrApi=JSON.parse(await readFile(new URL('../ycbcr-api.json',import.meta.url),'utf8'));
  assert.match(ycbcrApi.surface,/pub fn reconstruct_planar_into\(/);
  assert.match(ycbcrApi.surface,/pub fn from_u16\(/);
  assert.match(ycbcrApi.surface,/pub fn code\(/);
  assert.match(ycbcrApi.surface,/pub struct PlanarReconstructionOptions/);
  assert.ok(page.includes(`/blob/${ycbcrApi.revision}/zenpixels-convert/src/planar.rs`));
  assert.ok(page.includes('data-example="native_required_layout"'));
  const outputApi=JSON.parse(await readFile(new URL('../output-plan-api.json',import.meta.url),'utf8'));
  assert.ok(page.includes(`/blob/${outputApi.revision}/${outputApi.path}#L${outputApi.line}`));
  assert.match(outputApi.surface,/pub fn build\(/);
  assert.match(outputApi.surface,/pub fn convert_row\(/);
  assert.match(outputApi.surface,/pub fn lossless\(/);
  assert.match(outputApi.surface,/pub fn with_color_services\(/);
  for(const entry of improvements) {
    assert.ok(ids.includes(`change-${entry.id}`));
    for(const field of ['why','consumer','adapter','implementor','open']) assert.ok(entry[field]?.length,`${entry.id}: ${field}`);
    assert.ok(entry.signatures.length>0);
    assert.ok(entry.evidence.length>0);
    for(const [,target] of entry.evidence) if(!target.startsWith('https://')) await stat(new URL(`../../${target}`,import.meta.url));
  }
});


test('current frame contracts show compiled scopes and separate three API roles',async()=>{
  const html=await readFile(new URL('../_site/advanced.html',import.meta.url),'utf8');
  for(const role of ['consumer','adapter','implementor'])assert.ok(html.includes(`id="${role}"`));
  for(const name of ['frame_inspect','frame_policy_target','frame_conversion','frame_native_loan'])assert.ok(html.includes(`data-example="${name}"`));
  for(const text of ['FrameConversionOffer','MappedPlanes','preserving_presentation','Approximate quality','not yet merged or published'])assert.ok(html.includes(text));
  assert.equal((html.match(/data-example-source="docs\/examples\/frame_contracts.rs"/g)||[]).length,4);
  assert.ok(!html.includes('<details class="code-context"'),'short examples and setup stay visible');
});

test('caller guide leads with two-line pixel conversion and keeps implementation detail separate',async()=>{
 const html=await readFile(new URL('../_site/contracts.html',import.meta.url),'utf8');
 for(const text of ['codecs.decode(bytes)','codecs.encode(format'])assert.ok(html.replace(/<[^>]+>/g,'').includes(text));
 assert.ok(html.includes('href="advanced.html"'));
 assert.ok(html.includes('href="atlas.html"'));
 assert.ok(!html.includes('native words'));
 assert.ok(!html.includes('Migration in one pass'));
});

test('interactive Type & Architecture Atlas is offline-safe, secure, and covers all 8 crates',async()=>{
 const page=await readFile(new URL('atlas.html',root),'utf8');
 const script=await readFile(new URL('atlas-ui.mjs',root),'utf8');
 assert.ok(html.includes('href="atlas.html"'),'journeys nav links atlas.html');
 const codeHtml=await readFile(new URL('code.html',root),'utf8');
 assert.ok(codeHtml.includes('href="atlas.html"'),'code.html nav links atlas.html');
 assert.ok(!/href="[^"\n]*migration\.html/.test(page),'atlas.html must not link migration.html');
 const ids=[...page.matchAll(/\bid="([^"]+)"/g)].map(m=>m[1]);
 assert.equal(new Set(ids).size,ids.length,'atlas.html has duplicate IDs');
 for(const [,anchor] of page.matchAll(/href="#([^"]+)"/g)) assert.ok(ids.includes(anchor),anchor);
 for(const [,url] of page.matchAll(/(?:href|src)="([^"]+)"/g)) {
   if(url.startsWith('#')||url.startsWith('https://github.com/imazen/zencodec/')||url==='data:,') continue;
   assert.ok(!url.startsWith('http://')&&!url.startsWith('https://'),`unexpected external asset in atlas.html: ${url}`);
   assert.ok(!url.includes('..'),url);
   assert.ok((await stat(new URL(url,root))).isFile(),url);
 }
 assert.ok(!/<link[^>]+fonts\.googleapis|fonts\.gstatic/i.test(page),'no external Google Fonts');
 assert.ok(!script.includes('eval('),'atlas-ui.mjs must not call eval(');
 assert.ok(!script.includes('innerHTML'),'atlas-ui.mjs must not use innerHTML');
 assert.equal(Object.keys(ATLAS_LAYERS).length,5);
 assert.equal(ATLAS_SCENARIOS.length,6);
 for(const item of ATLAS_TYPES) {
   await stat(new URL(`../../${item.source}`,import.meta.url));
 }
});
