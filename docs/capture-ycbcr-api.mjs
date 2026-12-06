// Capture the shared borrowed planar reconstruction API from zenpixels 0.6.
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { writeFile } from 'node:fs/promises';
import { declarations } from './site/source.mjs';
const [checkout,revision]=process.argv.slice(2);
if(!checkout||!revision?.match(/^[0-9a-f]{40}$/))throw Error('usage: capture-ycbcr-api.mjs CHECKOUT FULL_COMMIT');
const specifications=[
  {path:'zenpixels/src/sample/plane.rs',scope:'pub enum ChromaSubsampling',methods:[],item:true},
  {path:'zenpixels/src/sample/plane.rs',scope:'pub enum ChromaSiting',methods:[],item:true},
  {path:'zenpixels/src/sample/plane.rs',scope:"impl<'a> CodePlane<'a>",methods:['from_u8','from_u16','width','height','encoding','code']},
  {path:'zenpixels-convert/src/planar.rs',scope:'pub struct PlanarReconstructionOptions',methods:[],item:true},
  {path:'zenpixels-convert/src/planar.rs',methods:['reconstruct_planar_f32','reconstruct_planar_into']},
];
const sources=specifications.map(spec=>{
  const source=checkout==='--github'
    ? Buffer.from(JSON.parse(execFileSync('gh',['api',`repos/imazen/zenpixels/contents/${spec.path}?ref=${revision}`],{encoding:'utf8',timeout:30000})).content,'base64').toString('utf8')
    : execFileSync('git',['-C',checkout,'show',`${revision}:${spec.path}`],{encoding:'utf8'});
  const {code,line}=declarations(source,spec);
  return {path:spec.path,line,source_sha256:createHash('sha256').update(source).digest('hex'),code};
});
const surface=`use zenpixels::{PixelFormat, sample::{CodePlane, CodePlaneError, SampleEncoding, ChromaSubsampling, ChromaSiting}};
use zenpixels_convert::planar::{PlanarReconstructionOptions, reconstruct_planar_f32, reconstruct_planar_into};
use whereat::At;

${sources.map(s=>s.code).join('\n\n')}\n`;
await writeFile(new URL('ycbcr-api.json',import.meta.url),JSON.stringify({repository:'imazen/zenpixels',revision,sources,surface,sha256:createHash('sha256').update(surface).digest('hex')},null,2)+'\n');
