const fs=require('node:fs'),http=require('node:http')
const { performance } = require('node:perf_hooks')
const { schedule, templates, delayUntil } = require('./replay-plan.cjs')
const out = require('node:path').join(__dirname, '../out/')
const group='joint',base=13970
const profiles=['claude','codex','agy','omp','pi']
const log=x=>fs.appendFileSync(out+group+'.jsonl',JSON.stringify({t:Date.now(),...x})+'\n')
const pad=' a'.repeat(2020)
function fixture(i,turn=100,stream=true){
  const profile=profiles[i%5],id='syn_sustain_'+profile+'_'+i, sid='lab-session-'+i
  const h={'user-agent':profile+'/0.0.1 synthetic-replay','x-request-id':id,'x-session-id':sid,'content-type':'application/json',accept:stream?'text/event-stream':'application/json'}
  const msgs=[]
  for(let j=1;j<turn;j++) msgs.push({role:'user',content:'synthetic question '+j+pad},{role:'assistant',content:'answer '+j+pad})
  msgs.push({role:'user',content:id})
  const schema={type:'object',properties:{x:{type:'string'}},required:['x']}
  const func={name:'lab_echo',description:'Synthetic only',parameters:schema}
  let path,body
  if(profile==='claude'){
    path='/v1/messages?beta=true'
    h['anthropic-version']='2023-06-01';h['x-claude-code-session-id']=sid
    body={model:'claude-sonnet-4-6',stream,max_tokens:120,system:[{type:'text',text:'lab only',cache_control:{type:'ephemeral'}}],tools:[{name:func.name,description:func.description,input_schema:schema}],messages:msgs.map(m=>({role:m.role,content:[{type:'text',text:m.content}]}))}
  }else if(profile==='codex'){
    path='/v1/responses';h.session_id=sid;h.originator='codex_cli_rs'
    body={model:'gpt-5.2',stream,store:false,instructions:'lab only',prompt_cache_key:sid,tools:[{type:'function',...func}],input:msgs.map(m=>({type:'message',role:m.role,content:[{type:m.role==='user'?'input_text':'output_text',text:m.content}]}))}
  }else if(profile==='agy'){
    path='/v1beta/models/gemini-2.5-pro:'+(stream?'streamGenerateContent?alt=sse':'generateContent')
    h['x-goog-api-client']='synthetic-agy/0'
    body={generationConfig:{maxOutputTokens:120},tools:[{functionDeclarations:[func]}],contents:msgs.map(m=>({role:m.role==='assistant'?'model':m.role,parts:[{text:m.content}]}))}
  }else{
    path='/v1/chat/completions'
    body={model:'gpt-4o',stream,...(stream?{stream_options:{include_usage:true}}:{}),tools:[{type:'function',function:func}],messages:profile==='omp'?msgs:msgs.map(m=>m.role==='user'?{role:m.role,content:[{type:'text',text:m.content}]}:m)}
    if(profile==='pi')body.user=sid
  }
  return {id,profile,sid,path,h,payload:JSON.stringify(body),turn,stream}
}
function decode(raw){
 let text=''
 for(const line of raw.split('\n')){
   if(!line.startsWith('data: {'))continue
   try{
     const m=JSON.parse(line.slice(6))
     text+=m.choices?.[0]?.delta?.content??m.candidates?.[0]?.content?.parts?.[0]?.text??m.delta?.text??(m.type==='response.output_text.delta'?m.delta:'')
   }catch{}
 }
 return text
}
const build=templates(fixture)
// Recheck at the send point after body assembly and filesystem checks.
function fire(i,due,monoDue){
 const {id,profile,sid,path,h,body,bytes,turn,stream}=build(i)
 const port=Number(base)+(i%2)
 const start=Date.now(),mono=performance.now()
 if(delayUntil(due,monoDue,start,mono)>0)return null
 log({ev:'send',t:start,mono,monoDue,i,port,profile,id,sid,turn,stream,bytes:bytes,due,late:start-due})
 return new Promise(resolve=>{
   let first,token,header,status,ingress,raw='',finished=false
   const finish=(err)=>{
     if(finished)return;finished=true;clearTimeout(timer)
     const echo=decode(raw).includes(id)
     const done=stream?(/message_stop|response\.completed|\[DONE\]|finishReason"\s*:\s*"STOP"/.test(raw)):raw.includes(id)
     log({ev:'result',id,status,header,first,token,streamError:/event: (error|response\.failed)|"error"\s*:\s*\{/.test(raw),ms:Date.now()-start,err,ingress,bytes:raw.length,echo,done,...(status===200&&done&&echo?{}:{sample:raw.slice(0,390)})})
     resolve()
   }
   const req=http.request({host:'127.0.0.1',port,path,method:'POST',headers:{...h,authorization:'Bearer sk-lab-only-user-1','x-api-key':'sk-lab-only-user-1','x-goog-api-key':'sk-lab-only-user-1','content-length':bytes}},res=>{
     res.setEncoding('utf8');header=Date.now()-start;status=res.statusCode;ingress=res.headers['x-kin-ingress-id']
     res.on('data',c=>{if(first==null){first=Date.now()-start;log({ev:'byte',id,status})}
     raw+=c
     if(raw.length>1048576){req.destroy(Error('unexpected replay size'));return}
     if(status===200&&token==null&&decode(raw).length>0){token=Date.now()-start;log({ev:'text',id})}})
     res.on('error',e=>finish(e.message));res.on('end',()=>finish(null));res.on('aborted',()=>finish('aborted'))
   })
   const timer=setTimeout(()=>req.destroy(Error('lab timeout')),660000)
   req.on('error',e=>finish(e.message));req.cork();for (const part of body)req.write(part);req.uncork();req.end()
 })
}
if (require.main === module) {
 const { mode } = require('./plan.json')
 const [label,port,count]=process.argv.slice(2)
 if (label !== group || port !== '13970' || Number(count) !== require('./replay-plan.cjs').plan(mode).count ||
     fs.existsSync(out+'joint.jsonl') || !fs.existsSync(out+'handshake') ||
     Object.values(require('node:os').networkInterfaces()).flat().some(n=>!n.internal))
   throw Error('requires a fresh, loopback-only joint lab')
 schedule(mode,fire,()=>fs.existsSync(out+'halt-issuance'),log).catch(e=>{console.error(e);process.exitCode=1})
}
module.exports={build,fixture}
