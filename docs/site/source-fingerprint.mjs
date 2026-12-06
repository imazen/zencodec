import { readFile, readdir, stat } from 'node:fs/promises';
import path from 'node:path';
import { createHash } from 'node:crypto';

async function rustFiles(dir) {
  const entries=await readdir(dir,{withFileTypes:true});
  const result=[];
  for(const entry of entries) {
    const file=path.join(dir,entry.name);
    if(entry.isDirectory())result.push(...await rustFiles(file));
    else if(file.endsWith('.rs'))result.push(file);
  }
  return result.sort();
}

export async function sourceFingerprint(root,directory) {
  const base=path.join(root,directory),hash=createHash('sha256');
  const files=[path.join(base,'Cargo.toml'),...await rustFiles(path.join(base,'src'))];
  const readme=path.join(base,'README.md');
  try {if((await stat(readme)).isFile())files.push(readme);}
  catch(error) {if(error.code!=='ENOENT')throw error;}
  // Match generate-code-catalog.py: the root embeds this required contract.
  if(directory==='.')files.push(path.join(base,'docs/native-strip-streaming.md'));
  for(const file of files) {
    hash.update(path.relative(root,file).split(path.sep).join('/')+'\0');
    hash.update(await readFile(file));hash.update('\0');
  }
  return hash.digest('hex');
}
