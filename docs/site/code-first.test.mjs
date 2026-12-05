import test from 'node:test';
import assert from 'node:assert/strict';
import { readFile, writeFile, mkdir, mkdtemp, rm } from 'node:fs/promises';
import { homedir } from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { createHash } from 'node:crypto';
import { implementation, catalogItems, sourceFingerprint, exampleImports, inlineContext } from './code-first.mjs';
import { codeFlows } from './code-first-data.mjs';
import { example } from './source.mjs';
const root=fileURLToPath(new URL('../../',import.meta.url));
const manifest=JSON.parse(await readFile(new URL('../.cache/code-api/manifest.json',import.meta.url),'utf8'));
test('catalog invalidation includes README text embedded in crate documentation',async()=>{
  const scratch=path.join(homedir(),'tmp');
  await mkdir(scratch,{recursive:true});
  const fixture=await mkdtemp(path.join(scratch,'zencodec-catalog-input-'));
  try {
    await mkdir(path.join(fixture,'src'));
    await mkdir(path.join(fixture,'docs'));
    await writeFile(path.join(fixture,'docs/native-strip-streaming.md'),'Embedded contract\n');
    await writeFile(path.join(fixture,'Cargo.toml'),'[package]\nname="fixture"\n');
    await writeFile(path.join(fixture,'src/lib.rs'),'#![doc = include_str!("../README.md")]\n');
    const absent=await sourceFingerprint(fixture,'.');
    await writeFile(path.join(fixture,'README.md'),'Original contract\n');
    const original=await sourceFingerprint(fixture,'.');
    assert.notEqual(original,absent);
    await writeFile(path.join(fixture,'README.md'),'Revised contract\n');
    assert.notEqual(await sourceFingerprint(fixture,'.'),original);
  } finally {await rm(fixture,{recursive:true,force:true});}
});
test('every catalog declaration survives rendering and metadata matches exact source inputs',async()=>{
  assert.equal(manifest.packages.length,8);
  for(const pkg of manifest.packages) {
    assert.equal(await sourceFingerprint(root,pkg.directory),pkg.fingerprint,pkg.name);
    const surface=await readFile(new URL(`../.cache/code-api/${pkg.name}.txt`,import.meta.url),'utf8');
    const metadata=await readFile(new URL(`../.cache/code-api/${pkg.name}.json`,import.meta.url),'utf8');
    assert.equal(createHash('sha256').update(metadata).digest('hex'),pkg.details_sha256);
    const items=catalogItems(surface,JSON.parse(metadata));
    assert.deepEqual(new Set(items.map(i=>i.signature)),new Set(surface.trim().split('\n')),pkg.name);
    assert.equal(new Set(items.map(i=>i.id)).size,items.length,`${pkg.name}: stable distinct IDs`);
    const published=JSON.parse(await readFile(new URL(`../_site/code-api/${pkg.name}.json`,import.meta.url),'utf8'));
    assert.deepEqual(published,items);
  }
});
test('every flow copies a complete source scope and preserves context on both sides',async()=>{
  assert.equal(new Set(codeFlows.map(f=>f.id)).size,codeFlows.length);
  for(const flow of codeFlows)for(const step of flow.steps) {
    const source=await readFile(root+step.file,'utf8');
    const parts=step.example?example(source,step.example):implementation(source,step.scope);
    assert.equal(parts.above+parts.focus+parts.below,parts.full);
    if(!step.example)assert.equal(parts.full,source);
    assert.ok(parts.focus.trim());
    assert.ok(step.api?.length||step.external?.length,flow.id);
  }
  const html=await readFile(new URL('../_site/code.html',import.meta.url),'utf8');
  const ids=[...html.matchAll(/\bid="([^"]+)"/g)].map(m=>m[1]);
  assert.equal(new Set(ids).size,ids.length);
  for(const [,hash] of html.matchAll(/href="#([^"]+)"/g))assert.ok(ids.includes(hash),hash);
  for(const flow of codeFlows)assert.ok(ids.includes(flow.id));
});
test('implementation extraction ignores Rust comments and strings but rejects ambiguous scopes',()=>{
  const source='use x::Y;\nimpl Foo { fn x() { let s = "}"; /* } */ } }\nfn after() {}';
  const parts=implementation(source,'impl Foo');
  assert.equal(parts.focus,'impl Foo { fn x() { let s = "}"; /* } */ } }');
  assert.throws(()=>implementation(source+source,'impl Foo'),/once/);
});

test('visible imports retain crate origins and multiline groups without fixture bodies',()=>{
  const above=`// use invented::Thing;
use zencodec::CodecSet;
use zencodecs::{
    JpegDecoderConfig, PngEncoderConfig,
};
fn helper() { let text = "use fake::Thing;"; }
`;
  assert.equal(exampleImports(above), `use zencodec::CodecSet;
use zencodecs::{
    JpegDecoderConfig, PngEncoderConfig,
};`);
});

test('Tokio journeys cover caller, adapter and codec responsibilities',()=>{
  for (const [id,role] of [['app-tokio','consumer'],['adapter-tokio','adapter'],['codec-async','implementor']]) {
    const flow=codeFlows.find(f=>f.id===id);
    assert.equal(flow.role,role);
    assert.equal(flow.steps.length,3);
    for(const step of flow.steps)assert.ok(step.title && step.why);
  }
});

test('short tails and example initialization stay visible without accordion controls',()=>{
  assert.equal(inlineContext('// explanation\nOk(image)\n}\n'),true);
  assert.equal(inlineContext('let policy = PolicySet::new()\n  .with_metadata(retention)\n  .with_workspace_limit(limit);',true),true);
  assert.equal(inlineContext('use a::A;\nuse b::B;\nuse c::C;',true),false);
  assert.equal(inlineContext('fn unrelated() {\n let x = 1;\n}\n',false),false);
});

test('same-named fields and methods retain their own contracts in either rustdoc order',()=>{
  const surface='pub zencodec::policy::DecodePolicy::strict: bool\npub fn zencodec::policy::DecodePolicy::strict() -> Self';
  const details=[
    {path:'zencodec::policy::DecodePolicy::strict',kind:'struct_field',file:'src/policy.rs',line:81,docs:'Field contract'},
    {path:'zencodec::policy::DecodePolicy::strict',kind:'function',file:'src/policy.rs',line:103,docs:'Constructor contract'},
  ];
  for(const order of [details,[...details].reverse()]) {
    const items=catalogItems(surface,order);
    assert.equal(items[0].detail.docs,'Field contract');
    assert.equal(items[1].detail.docs,'Constructor contract');
  }
});
