import {chromium} from 'playwright';
import {serve} from '../preview.mjs';
import {once} from 'node:events';
import {writeFileSync} from 'node:fs';
import {join} from 'node:path';
const server=serve();
await once(server,'listening');
const browser=await chromium.launch({executablePath:process.env.XT_TEST_CHROMIUM,args:['--enable-unsafe-swiftshader']});
try {
  const page=await browser.newPage({viewport:{width:1400,height:940},deviceScaleFactor:process.argv.includes('--save')?2:1});
  page.on('pageerror',err=>console.log(String(err)));
  page.on('console',msg=>console.log(msg.type(),msg.text().slice(0,200)));
  const home='http://127.0.0.1:'+server.address().port;
  await page.goto(home+'/?poster');
  await page.evaluate(()=>document.fonts.ready);
  await page.waitForSelector('.scene[data-poster]',{timeout:12000});
  if(process.env.XT_TEST_SCREENSHOTS) await page.screenshot({path:join(process.env.XT_TEST_SCREENSHOTS,'xt-web-review.png')});
  if(process.argv.includes('--save')){
    const data=await page.getAttribute('.scene','data-poster');
    if(!data.startsWith('data:image/webp;base64,')) throw Error('Expected a WebP frame');
    writeFileSync('src/junction.webp',Buffer.from(data.split(',')[1],'base64'));
  }
}finally {await browser.close();server.close();}
