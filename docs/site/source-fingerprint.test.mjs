import test from 'node:test';
import assert from 'node:assert/strict';
import { mkdir, mkdtemp, writeFile, rm } from 'node:fs/promises';
import { homedir } from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { spawnSync } from 'node:child_process';
import { sourceFingerprint } from './source-fingerprint.mjs';

const generator=fileURLToPath(new URL('../generate-code-catalog.py',import.meta.url));
function pythonFingerprint(root,directory) {
  const result=spawnSync('python3',['-c',
    'import importlib.util,sys; from pathlib import Path; s=importlib.util.spec_from_file_location("catalog",sys.argv[1]); m=importlib.util.module_from_spec(s); s.loader.exec_module(m); print(m.fingerprint(Path(sys.argv[2]),sys.argv[3]))',
    generator,root,directory],{encoding:'utf8',env:{...process.env,PYTHONDONTWRITEBYTECODE:'1'}});
  assert.equal(result.status,0,result.stderr);
  return result.stdout.trim();
}
async function fixture(run) {
  const scratch=path.join(homedir(),'tmp');
  await mkdir(scratch,{recursive:true});
  const root=await mkdtemp(path.join(scratch,'zencodec-fingerprint-parity-'));
  try {
    await mkdir(path.join(root,'src/nested'),{recursive:true});
    await mkdir(path.join(root,'docs'));
    await writeFile(path.join(root,'Cargo.toml'),'[package]\nname="fixture"\n');
    await writeFile(path.join(root,'src/lib.rs'),'pub mod nested;\n');
    await writeFile(path.join(root,'src/nested/mod.rs'),'pub struct Example;\n');
    await run(root);
  } finally {await rm(root,{recursive:true,force:true});}
}
test('JavaScript consumer and Python producer hash the same embedded contract and README',async()=>{
  await fixture(async root=>{
    const contract=path.join(root,'docs/native-strip-streaming.md');
    await writeFile(contract,'Original embedded contract\n');
    const original=await sourceFingerprint(root,'.');
    assert.equal(original,pythonFingerprint(root,'.'));
    await writeFile(contract,'Revised embedded contract\n');
    const revised=await sourceFingerprint(root,'.');
    assert.notEqual(revised,original);
    assert.equal(revised,pythonFingerprint(root,'.'));
    await writeFile(path.join(root,'README.md'),'Crate documentation\n');
    const withReadme=await sourceFingerprint(root,'.');
    assert.notEqual(withReadme,revised);
    assert.equal(withReadme,pythonFingerprint(root,'.'));
  });
});
test('missing required root contract fails while nested crates use their own source inputs',async()=>{
  await fixture(async root=>{
    await assert.rejects(sourceFingerprint(root,'.'),{code:'ENOENT'});
    await mkdir(path.join(root,'member/src'),{recursive:true});
    await writeFile(path.join(root,'member/Cargo.toml'),'[package]\nname="member"\n');
    await writeFile(path.join(root,'member/src/lib.rs'),'pub struct Member;\n');
    assert.equal(await sourceFingerprint(root,'member'),pythonFingerprint(root,'member'));
  });
});
