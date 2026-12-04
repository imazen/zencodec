// Capture named source declarations from the same immutable integration used by examples.
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { writeFile } from 'node:fs/promises';
import { readFileSync } from 'node:fs';
import path from 'node:path';
import { declarations, snapshotMethods } from './site/source.mjs';
const [checkout,revision,mode]=process.argv.slice(2);
if(!checkout||!revision?.match(/^[0-9a-f]{40}$/))throw Error('usage: capture-integration-api.mjs CHECKOUT FULL_COMMIT');
if(mode && mode!=='--export')throw Error('unknown capture mode');
// A lane can hand over immutable source without sharing its live Git checkout.
// The revision and hashes are recorded alongside its git-archive export.
let hashes;
if(mode==='--export') {
  if(readFileSync(`${checkout}.revision`,'utf8').trim()!==revision)throw Error('export revision mismatch');
  hashes=new Map(readFileSync(`${checkout}.sha256sums`,'utf8').trim().split('\n').map(line=>{
    const match=line.match(/^([a-f0-9]{64})  (?:\.\/)?(.+)$/);
    if(!match)throw Error('invalid export hash manifest');
    return [match[2],match[1]];
  }));
}
const read=file=>{
  if(!hashes)return execFileSync('git',['-C',checkout,'show',`${revision}:${file}`],{encoding:'utf8'});
  const text=readFileSync(path.join(checkout,file),'utf8');
  if(createHash('sha256').update(text).digest('hex')!==hashes.get(file))throw Error(`export hash mismatch: ${file}`);
  return text;
};
const file='zencodecs/src/checked_transcode.rs';
const asyncFile='zencodecs/src/checked_transcode/asynchronous.rs';
const pubFile='zencodecs/src/checked_transcode/publication.rs';
const snapshot=read('docs/public-api/zencodecs.features.txt');
const allMethods=snapshotMethods(snapshot,'checked_transcode::TranscodeRequest');
const asyncMethods=['transcode_async','transcode_async_with'].filter(m=>allMethods.includes(m));
const pubMethods=['transcode_for_publication'].filter(m=>allMethods.includes(m));
const syncMethods=allMethods.filter(m=>!asyncMethods.includes(m)&&!pubMethods.includes(m));
if(!syncMethods.length||!asyncMethods.length)throw Error('Missing integration API');
const imports=`use std::sync::Arc;
use zencodec::{
    At, CodecSet, ImageFormat,
    encode::EncodeOutput,
    operation::{self, OperationReport, Outcome, OperationPolicy, PolicySet, MetadataTransfer},
    storage::StorageBudget,
};
use zencodec_io::{DriveOptions, tokio_io::AsyncSource};
use zenpixels::PixelFormat;
use zenpixels_convert::{ConvertPolicy, OutputSignaling, cms::CmsBackend};
use zencodecs::checked_transcode::{Error, Stage, TranscodeRequest};`;
const inner=code=>code.replace(/^impl TranscodeRequest \{\n/,'').replace(/\n\}$/,'');
const requestBody=[
  inner(declarations(read(file),{scope:'impl TranscodeRequest {',methods:syncMethods}).code),
  inner(declarations(read(asyncFile),{scope:'impl TranscodeRequest {',methods:asyncMethods}).code),
  ...(pubMethods.length?[inner(declarations(read(pubFile),{scope:'impl TranscodeRequest {',methods:pubMethods}).code)]:[]),
].join('\n\n');
const surface=[imports,
  `impl TranscodeRequest {\n${requestBody}\n}`,
  declarations(read(file),{scope:'impl Error {',methods:['stage','report']}).code,
].join('\n\n')+'\n';
await writeFile(new URL('integration-api.json',import.meta.url),JSON.stringify({
  repository:'imazen/zenpipe',revision,path:file,related_paths:[asyncFile,...(pubMethods.length?[pubFile]:[])],
  features:'checked-transcode-async',surface,sha256:createHash('sha256').update(surface).digest('hex'),
},null,2)+'\n');
