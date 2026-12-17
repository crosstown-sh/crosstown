import {createServer} from 'node:http';
import {readFile} from 'node:fs/promises';
import {packages} from './packages.mjs';
import {basename} from 'node:path';
import {fileURLToPath} from 'node:url';
import {resolve, extname} from 'node:path';

const root=fileURLToPath(new URL('dist/',import.meta.url));
export function serve(port=0, archive, linuxArm, linuxX64, intelMac){
  const {downloads,inject}=packages(archive,linuxArm,linuxX64,false,intelMac);
  const types={'.html':'text/html; charset=utf-8','.css':'text/css','.js':'text/javascript','.woff2':'font/woff2','.svg':'image/svg+xml','.png':'image/png','.jpg':'image/jpeg','.xml':'application/xml','.webp':'image/webp','.json':'application/json','.txt':'text/plain'};
  return createServer(async (req,res)=>{
    try{
      const url=new URL(req.url,'http://localhost');
      const path=decodeURIComponent(url.pathname);
      if(downloads.has(path)){
        const {bytes,type}=downloads.get(path);
        res.writeHead(200,{'Content-Type':type,'Content-Disposition':'attachment; filename="'+basename(path)+'"',
          'Content-Length':bytes.length,'Cache-Control':'no-store','X-Content-Type-Options':'nosniff'});
        return res.end(bytes);
      }
      const file=resolve(root,'.'+path+(path.endsWith('/')?'index.html':''));
      if(!file.startsWith(root) || !types[extname(file)]) throw Error();
      let body=await readFile(file);
      if(downloads.size && file===resolve(root,'docs/index.html')){
        body=inject(body.toString());
        res.setHeader('Cache-Control','no-store');
      }
      res.writeHead(200,{'Content-Type':types[extname(file)],'X-Content-Type-Options':'nosniff'});
      res.end(body);
    }catch{res.writeHead(404);res.end('Page not found');}
  }).listen(port,'127.0.0.1');
}
if(resolve(process.argv[1])===fileURLToPath(import.meta.url)){
  const server=serve(Number(process.env.PORT||4321),process.env.XT_PREVIEW_APP,process.env.XT_PREVIEW_LINUX_ARM64,process.env.XT_PREVIEW_LINUX_X64,process.env.XT_PREVIEW_APP_INTEL);
  server.on('listening',()=> console.log('http://127.0.0.1:'+server.address().port+'/'));
}
