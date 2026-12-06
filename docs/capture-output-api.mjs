// Capture the exact conversion methods used by the pinned zenpixels-convert.
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { writeFile } from 'node:fs/promises';
import { declarations } from './site/source.mjs';
const [checkout,revision]=process.argv.slice(2);
if(!checkout||!revision?.match(/^[0-9a-f]{40}$/))throw Error('usage: capture-output-api.mjs CHECKOUT FULL_COMMIT');
const file='zenpixels-convert/src/plan.rs';
const readSource=path=>checkout==='--github'
  ? Buffer.from(JSON.parse(execFileSync('gh',['api',`repos/imazen/zenpixels/contents/${path}?ref=${revision}`],{encoding:'utf8',timeout:30000})).content,'base64').toString('utf8')
  : execFileSync('git',['-C',checkout,'show',`${revision}:${path}`],{encoding:'utf8'});
const source=readSource(file);
const {code,line}=declarations(source,{scope:'impl RowPlan {',methods:[
  'build','build_with_pulse','source_format','destination_format','output_claims','is_identity','convert_row','convert_row_at',
]});
const policyPath='zenpixels-convert/src/policy.rs';
const policySource=readSource(policyPath);
const policy=declarations(policySource,{scope:'impl ConvertPolicy {',methods:[
  'lossless','working_linear','display_sdr','permissive','with_gamut','with_depth','with_cms','with_color_services','with_source_claims',
]});
const surface=`use alloc::sync::Arc;
use how_far::Pulse;
use zenpixels::{PixelFormat, SampleClaims};
use zenpixels_convert::{CmsBackend, ColorServices, ConvertError, ConvertPolicy, DepthPolicy, DiffuseWhite, GamutPolicy, Nits, RowPlan};
use whereat::At;

${code}\n\n${policy.code}\n`;
await writeFile(new URL('output-plan-api.json',import.meta.url),JSON.stringify({
  repository:'imazen/zenpixels',revision,path:file,line,
  policy:{path:policyPath,line:policy.line,source_sha256:createHash('sha256').update(policySource).digest('hex')},
  source_sha256:createHash('sha256').update(source).digest('hex'),
  surface,sha256:createHash('sha256').update(surface).digest('hex'),
},null,2)+'\n');
