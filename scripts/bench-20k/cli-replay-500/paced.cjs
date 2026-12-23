const {untilHeld}=require('./hold.cjs')
const http=require('node:http'),fs=require('node:fs')
const spec=require('./replay-plan.cjs').plan(require('./plan.json').mode)
const output=require('node:path').join(__dirname,'../out/')
const cnt={},log=x=>fs.appendFileSync(output+'upstream.jsonl',JSON.stringify({t:Date.now(),...x})+'\n')
if (Object.values(require('node:os').networkInterfaces()).flat().some(n=>!n.internal)) throw Error('isolated replay only')
http.createServer({requestTimeout:0},async(req,res)=>{
  let chunks=[]; for await(const chunk of req) chunks.push(chunk)
  let b=Buffer.concat(chunks); chunks=null
  const path=req.url.replace(/^\/(anthropic|openai_chat|openai_responses|gemini)-\d{3}(?=\/)/,''), ep=req.url.split('/')[1]
  let id=b.subarray(-8192).toString().match(/syn_[a-z0-9]+_[a-z]+_\d+/g)?.at(-1)||'missing'
  const [_,group,profile,index]=id.split('_'), start=Date.now()
  const hold=group==='sustain' ? spec.hold(Number(index)) : 0
  let m=JSON.parse(b.toString()),messages=m.contents||m.input||m.messages||[], features={tools:!!m.tools?.length,round:messages.length,stream:m.stream??path.includes('streamGenerateContent'),cache:!!m.prompt_cache_key,ua:req.headers['user-agent']?.slice(0,42)}
  m=null;messages=null
  const key=group+'/'+ep;cnt[key]=(cnt[key]||0)+1
  log({ev:'start',id,ep,path,active:cnt[key],hold,bytes:b.length,...features})
  let heartbeat,cancelHold,elapsed
  res.on('close',()=>{clearInterval(heartbeat);cancelHold?.();log({ev:'end',id,ep,active:--cnt[key],ms:Date.now()-start,held_ms:elapsed,ok:res.writableFinished})})
  const r=http.request({host:'127.0.0.1',port:41873,method:'POST',path,headers:{'content-type':'application/json','content-length':b.length,'anthropic-version':'2023-06-01',accept:'text/event-stream'}},async response=>{
    let out=[];for await(const c of response) out.push(c)
    let raw=Buffer.concat(out).toString()
    log({ev:'reply',id,code:response.statusCode,echo:raw.includes(id),len:raw.length,ms:Date.now()-start})
    res.writeHead(response.statusCode,{'Content-Type':response.headers['content-type']||'text/event-stream','Cache-Control':'no-cache'})
    if(!hold||response.statusCode!==200||res.destroyed){res.end(raw);return}
    let f=raw.split('\n\n'),k=f.findIndex(x=>/content_block_delta|output_text\.delta|\"content\":\"cli-|\"text\":\"cli-/.test(x))
    if(k>=0&&k<f.length-2&&!/message_stop|response.completed|finishReason.*STOP/.test(f[k])) res.write(f.splice(0,k+1).join('\n\n')+'\n\n')
    else res.write(': waiting\n\n')
    heartbeat=setInterval(()=>res.write(': heartbeat\n\n'),8000)
    cancelHold=untilHeld(hold,ms=>{elapsed=ms;clearInterval(heartbeat);res.end(f.join('\n\n'))})
  })
  r.on('error',err=>{log({ev:'failure',id,error:err.message});res.writeHead(502);res.end()})
  r.end(b);b=null
}).listen(41725,'127.0.0.1',()=>log({ev:'ready'}))
