import { build } from 'esbuild';
import { gzipSync } from 'fflate';
import { readFileSync, writeFileSync } from 'node:fs';

// Commit only compressed output: cargo builds (including offline ones) need no Node installation.
const bundle = await build({
  entryPoints: ['src/live.tsx', 'src/live.css'], outdir: 'public', bundle: true,
  define: { 'process.env.NODE_ENV': '"production"' }, target: 'es2022',
  minify: true, legalComments: 'eof', write: false,
});
for (const file of bundle.outputFiles) {
  const path = file.path + '.gz';
  const bytes = gzipSync(file.contents, { level: 9, mtime: 0 });
  if (!process.argv.includes('--check')) writeFileSync(path, bytes);
  else if (!readFileSync(path).equals(bytes)) throw Error(`Rebuild stale ${path} with npm run build`);
}
