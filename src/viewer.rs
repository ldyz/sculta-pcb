// Read-only web viewer: shows the workspace state, event log and rendered
// schematic/board images, auto-refreshing every 2 seconds.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::json;

use crate::project;
use crate::symlib::SymLib;

const PAGE: &str = r#"<!doctype html>
<html><head><meta charset="utf-8"><title>sculta-pcb viewer</title>
<meta name="viewport" content="width=device-width, initial-scale=1">
<style>
 body{font-family:system-ui,sans-serif;margin:0;background:#12141a;color:#dde3ee}
 header{padding:10px 16px;background:#1b1f2a;display:flex;gap:12px;align-items:baseline;border-bottom:1px solid #2a3040;flex-wrap:wrap}
 header h1{font-size:16px;margin:0}
 #dot{width:10px;height:10px;border-radius:50%;background:#666;display:inline-block}
 main{display:grid;grid-template-columns:1fr 1fr;gap:12px;padding:12px}
 @media(max-width:900px){main{grid-template-columns:1fr}}
 .card{background:#1b1f2a;border-radius:8px;padding:10px;min-width:0}
 .card h2{font-size:13px;margin:0 0 8px;color:#8fa3c0;text-transform:uppercase;letter-spacing:.05em}
 .card img{max-width:100%;background:#fff;border-radius:4px;display:block}
 pre{background:#0e1015;padding:8px;border-radius:4px;overflow:auto;font-size:12px;margin:0;max-height:280px}
 .pill{font-size:12px;padding:2px 8px;border-radius:10px;background:#2a3040}
 .ok{background:#14432a;color:#7ee2a8}.bad{background:#4a1d1d;color:#f2a0a0}
 .liveon{background:#4a2f10;color:#ffd479}
 .livebar{margin-top:6px;font-size:12px;color:#9fb0c8;min-height:18px}
 #liveprog{width:100%;height:6px;display:none;margin-top:4px}
 .replaybar{display:none;margin-top:8px;gap:4px;align-items:center;flex-wrap:wrap}
 .replaybar button,.replaybar select{background:#2a3040;color:#dde3ee;border:1px solid #3a4255;border-radius:4px;padding:2px 7px;font-size:12px;cursor:pointer}
 .replaybar button:hover{background:#3a4255}
 .replaybar input[type=range]{flex:1;min-width:120px}
 .replayinfo{margin-top:4px;font-size:12px;color:#9fb0c8;min-height:18px}
 .replaybar button.on{background:#4a2f10;color:#ffd479}
</style></head><body>
<header><h1>sculta-pcb</h1><span id="dot"></span><span class="pill" id="status">loading…</span><span class="pill" id="route"></span><span class="pill" id="livephase">live idle</span></header>
<main>
 <div class="card"><h2>Schematic</h2><img id="sch" alt="schematic"></div>
 <div class="card"><h2>Board</h2><img id="brd" alt="board"><div class="livebar"><span id="livedetail"></span><progress id="liveprog" max="1" value="0"></progress></div>
  <div class="replaybar" id="replaybar">
   <button id="rfirst" title="第一帧">⏮</button><button id="rprev" title="上一帧">◀</button><button id="rplay" title="播放/暂停">▶</button><button id="rnext" title="下一帧">▶|</button><button id="rlast" title="最后一帧">⏭</button>
   <input type="range" id="rrange" min="0" max="0" value="0">
   <select id="rspeed" title="播放速度"><option value="0.5">0.5×</option><option value="1" selected>1×</option><option value="2">2×</option><option value="4">4×</option><option value="8">8×</option></select>
   <button id="rlive" title="返回实时画面">实时</button>
  </div><div id="replayinfo" class="replayinfo"></div>
  <div class="replaybar" id="eventbar">
   <span class="pill">事件回放</span>
   <button id="efirst" title="第一条事件">⏮</button><button id="eprev" title="上一条事件">◀</button><button id="eplay" title="播放/暂停">▶</button><button id="enext" title="下一条事件">▶|</button><button id="elast" title="最后一条事件">⏭</button>
   <input type="range" id="erange" min="0" max="0" value="0">
   <select id="espeed" title="播放速度"><option value="0.5">0.5×</option><option value="1" selected>1×</option><option value="2">2×</option><option value="4">4×</option><option value="8">8×</option></select>
   <button id="elive" title="返回实时画面">实时</button>
  </div><div id="eventinfo" class="replayinfo"></div></div>
 <div class="card"><h2>State</h2><pre id="state"></pre></div>
 <div class="card"><h2>Events</h2><pre id="events"></pre></div>
</main>
<script>
const $=id=>document.getElementById(id);
let prev='';
let stateInfo=null, liveInfo=null, currBoard='';
let history=[], histSig='', replayMode=false, replayIdx=0, replayPlaying=false, replayTimer=null;
let eventList=[], eventCount=0, eventReplayMode=false, eventReplayIdx=0, eventReplayPlaying=false, eventReplayTimer=null;
let eventPlayToken=0, efCache=new Map(), efPending=new Map(), efGeneration=0, efCurrentURL='';
let erangeTimer=null;
let lastHistCheck=0;
const STALE_MS=12000;
function setBoard(src){ if(src && src!==currBoard){ currBoard=src; $('brd').src=src; } }
function isLiveActive(){
  if(!liveInfo || !liveInfo.seq || liveInfo.phase==='idle') return false;
  const age=Date.now()-(liveInfo.ts_ms||0);
  return !liveInfo.done && age<STALE_MS;
}
function updateBoard(){
  if(replayMode || eventReplayMode) return;
  if(!liveInfo || !liveInfo.seq || liveInfo.phase==='idle'){
    const t=stateInfo && stateInfo.mtimes && stateInfo.mtimes['board.png'];
    if(t) setBoard('/file/board.png?t='+t);
    return;
  }
  const active=isLiveActive();
  const bt=stateInfo && stateInfo.mtimes && stateInfo.mtimes['board.png'];
  if(!active && bt && bt >= (liveInfo.ts_ms||0)){
    setBoard('/file/board.png?t='+bt);
  } else {
    setBoard('/live.svg?seq='+liveInfo.seq);
  }
}
function updateLiveBadge(){
  const el=$('livephase'), d=$('livedetail'), pg=$('liveprog');
  if(!liveInfo || !liveInfo.seq || liveInfo.phase==='idle'){
    el.textContent='live idle'; el.className='pill'; d.textContent=''; pg.style.display='none'; return;
  }
  const age=Date.now()-(liveInfo.ts_ms||0);
  const active=!liveInfo.done && age<STALE_MS;
  if(active){ el.textContent='● LIVE '+(liveInfo.phase||''); el.className='pill liveon'; }
  else if(liveInfo.done){ el.textContent='live done ('+(liveInfo.phase||'')+')'; el.className='pill ok'; }
  else { el.textContent='live stale'; el.className='pill bad'; }
  let txt=(liveInfo.detail||'');
  if(liveInfo.total>0 && liveInfo.step!=null) txt+='  ['+liveInfo.step+'/'+liveInfo.total+']';
  if(liveInfo.tracks!=null) txt+='  tracks='+liveInfo.tracks+' vias='+liveInfo.vias;
  d.textContent=txt;
  if(active && liveInfo.total>0){ pg.style.display='block'; pg.max=liveInfo.total; pg.value=liveInfo.step||0; } else pg.style.display='none';
}
function replayLabel(i){
  const f=history[i]; if(!f) return '';
  let txt=`回看 ${i+1}/${history.length} · ${f.phase||''} · ${f.detail||''}`;
  if(f.total>0 && f.step!=null) txt+=`  [${f.step}/${f.total}]`;
  if(f.tracks!=null) txt+=`  tracks=${f.tracks} vias=${f.vias}`;
  const t0=history[0] && history[0].ts_ms;
  if(t0 && f.ts_ms) txt+=`  t=${((f.ts_ms-t0)/1000).toFixed(1)}s`;
  return txt;
}
function updateReplayBar(){
  const bar=$('replaybar'), info=$('replayinfo');
  if(history.length){
    bar.style.display='flex';
    $('rrange').max=history.length-1;
    if(!replayMode){
      $('rrange').value=Math.min(history.length-1,replayIdx);
      info.textContent=`回看：${history.length} 帧 · 点 ▶ 播放或拖动时间轴`;
      $('rlive').className='pill';
      $('rplay').textContent='▶';
    } else {
      $('rrange').value=replayIdx;
      info.textContent=replayLabel(replayIdx);
      $('rlive').className='pill on';
      $('rplay').textContent=replayPlaying?'⏸':'▶';
    }
  } else {
    bar.style.display='none';
    info.textContent='';
  }
}
function showReplayFrame(i){
  if(!history.length) return;
  i=Math.max(0,Math.min(history.length-1,i));
  replayIdx=i;
  const f=history[i];
  setBoard('/history/'+f.file);
  $('rrange').value=i;
  $('replayinfo').textContent=replayLabel(i);
  $('rplay').textContent=replayPlaying?'⏸':'▶';
}
function stopReplayTimer(){ if(replayTimer){clearTimeout(replayTimer);replayTimer=null;} }
function pauseReplay(){ replayPlaying=false; stopReplayTimer(); $('rplay').textContent='▶'; }
function delayFor(i){
  let base=140;
  if(i>0 && history[i] && history[i-1]){
    const d=(history[i].ts_ms||0)-(history[i-1].ts_ms||0);
    if(d>0) base=Math.min(1000,Math.max(30,d));
  }
  const sp=parseFloat($('rspeed').value)||1;
  return base/sp;
}
function scheduleNext(){
  stopReplayTimer();
  if(!replayPlaying || !replayMode) return;
  if(replayIdx>=history.length-1){ replayPlaying=false; $('rplay').textContent='▶'; return; }
  replayTimer=setTimeout(()=>{
    if(!replayPlaying || !replayMode) return;
    if(replayIdx>=history.length-1){ replayPlaying=false; $('rplay').textContent='▶'; return; }
    showReplayFrame(replayIdx+1);
    scheduleNext();
  }, delayFor(replayIdx+1));
}
function enterReplay(){
  if(eventReplayMode){
    eventReplayPlaying=false; eventPlayToken++; stopEventTimer(); eventReplayMode=false;
    $('eplay').textContent='▶'; $('elive').className='pill'; updateEventBar();
  }
  replayMode=true;
  $('rlive').className='pill on';
}
function playPause(){
  if(!history.length) return;
  if(replayPlaying){ pauseReplay(); return; }
  if(!replayMode){ enterReplay(); replayIdx=0; }
  else if(replayIdx>=history.length-1){ replayIdx=0; }
  replayPlaying=true;
  showReplayFrame(replayIdx);
  scheduleNext();
}
function exitReplay(){
  replayPlaying=false; stopReplayTimer(); replayMode=false;
  $('rplay').textContent='▶'; $('rlive').className='pill';
  updateBoard(); updateLiveBadge(); updateReplayBar();
}
async function loadHistory(){
  try{
    const r=await fetch('/history.jsonl',{cache:'no-store'});
    if(!r.ok) return;
    const txt=await r.text();
    const arr=[];
    for(const line of txt.split('\n')){
      if(!line.trim()) continue;
      try{ arr.push(JSON.parse(line)); }catch(e){}
    }
    const sig=arr.length+'|'+(arr[0]?arr[0].gen+':'+arr[0].seq+':'+arr[0].ts_ms:'');
    if(sig===histSig) return;
    const prevGen=history.length?history[0].gen:null;
    histSig=sig; history=arr;
    const newGen=arr.length?arr[0].gen:null;
    if(replayMode && prevGen!==null && newGen!==prevGen){ replayPlaying=false; stopReplayTimer(); replayMode=false; }
    if(replayMode && !history.length){ exitReplay(); return; }
    if(replayMode){ replayIdx=Math.min(replayIdx,history.length-1); showReplayFrame(replayIdx); }
    $('rrange').max=Math.max(0,history.length-1);
    updateReplayBar();
  }catch(e){}
}
function wireReplay(){
  $('rplay').onclick=playPause;
  $('rfirst').onclick=()=>{ if(!history.length) return; enterReplay(); pauseReplay(); showReplayFrame(0); };
  $('rprev').onclick=()=>{ if(!history.length) return; enterReplay(); pauseReplay(); showReplayFrame(replayIdx-1); };
  $('rnext').onclick=()=>{ if(!history.length) return; enterReplay(); pauseReplay(); showReplayFrame(replayIdx+1); };
  $('rlast').onclick=()=>{ if(!history.length) return; enterReplay(); pauseReplay(); showReplayFrame(history.length-1); };
  $('rrange').oninput=e=>{ if(!history.length) return; enterReplay(); pauseReplay(); showReplayFrame(+e.target.value); };
  $('rspeed').onchange=()=>{ if(replayPlaying) scheduleNext(); };
  $('rlive').onclick=exitReplay;
}
function eventLabel(i){
  const e=eventList[i]; if(!e) return '';
  const f=v=>(typeof v==='number')?(Math.round(v*1000)/1000).toString():v;
  const s=e.op||'';
  switch(s){
    case 'part_add': return `part_add ${e.reference} (${e.value||''})`+(e.footprint?` [${e.footprint}]`:'');
    case 'part_remove': return `part_remove ${e.reference}`;
    case 'net_set': return `net_set ${e.name} (${(e.pins||[]).length} pins)`;
    case 'net_remove': return `net_remove ${e.name}`;
    case 'board': return `board ${e.width??'?'}×${e.height??'?'} mm · ${e.layers||2} 层`;
    case 'place': return `place ${e.reference} @ (${f(e.x)}, ${f(e.y)}) rot ${f(e.rot||0)}`+(e.side?' '+e.side:'');
    case 'pour': return `pour ${e.net} ${e.layer||'B.Cu'}`;
    case 'pour_remove': return `pour_remove ${e.net}`;
    case 'track_add': return `track_add ${e.net} ${e.layer||'F.Cu'} (${f(e.x1)},${f(e.y1)})→(${f(e.x2)},${f(e.y2)}) w=${f(e.width??0.2)}`;
    case 'track_remove': return `track_remove (${f(e.x1)},${f(e.y1)})→(${f(e.x2)},${f(e.y2)})`;
    case 'via_add': return `via_add ${e.net} (${f(e.x)},${f(e.y)})`;
    case 'via_remove': return `via_remove (${f(e.x)},${f(e.y)})`;
    case 'pad_edit': return `pad_edit ${e.reference}`+(e.pad?` pad ${e.pad}`:'');
    case 'keepout_add': return `keepout_add (${f(e.x1)},${f(e.y1)})-(${f(e.x2)},${f(e.y2)})`;
    case 'keepout_remove': return `keepout_remove (${f(e.x1)},${f(e.y1)})-(${f(e.x2)},${f(e.y2)})`;
    case 'model_set': return `model_set ${e.reference}`;
    case 'routed': return 'routed ✓';
    case 'drc_fix': return 'drc_fix';
    default: return s || JSON.stringify(e);
  }
}
function updateEventBar(){
  const bar=$('eventbar'), info=$('eventinfo');
  if(eventCount){
    bar.style.display='flex';
    $('erange').max=eventCount-1;
    if(!eventReplayMode){
      $('erange').value=Math.min(eventCount-1,eventReplayIdx);
      info.textContent=`事件回放：${eventCount} 条事件 · 点 ▶ 从头回放或拖动时间轴`;
      $('elive').className='pill';
      $('eplay').textContent='▶';
    } else {
      $('erange').value=eventReplayIdx;
      info.textContent=`事件回放 ${eventReplayIdx+1}/${eventCount} · `+eventLabel(eventReplayIdx);
      $('elive').className='pill on';
      $('eplay').textContent=eventReplayPlaying?'⏸':'▶';
    }
  } else {
    bar.style.display='none';
    info.textContent='';
  }
}
function clearEventFrameCache(){
  efGeneration++;
  for(const url of efCache.values()){ if(url!==efCurrentURL) URL.revokeObjectURL(url); }
  efCache.clear(); efPending.clear();
}
function getEventFrame(i){
  if(efCache.has(i)) return Promise.resolve(efCache.get(i));
  if(efPending.has(i)) return efPending.get(i);
  const gen=efGeneration;
  const p=fetch('/event_frame.svg?i='+i,{cache:'no-store'}).then(async r=>{
    if(!r.ok) throw new Error('HTTP '+r.status);
    const blob=await r.blob();
    const url=URL.createObjectURL(blob);
    if(gen!==efGeneration){ URL.revokeObjectURL(url); throw new Error('stale'); }
    efCache.set(i,url);
    efPending.delete(i);
    if(efCache.size>1200){
      for(const [k,u] of efCache){
        if(efCache.size<=1200) break;
        if(u===efCurrentURL) continue;
        URL.revokeObjectURL(u); efCache.delete(k);
      }
    }
    return url;
  }).catch(e=>{ efPending.delete(i); throw e; });
  efPending.set(i,p);
  return p;
}
function prefetchEventFrame(i){
  if(i>=0 && i<eventCount && !efCache.has(i) && !efPending.has(i)) getEventFrame(i).catch(()=>{});
}
async function showEventFrame(i){
  if(!eventCount) return;
  i=Math.max(0,Math.min(eventCount-1,i));
  eventReplayIdx=i;
  $('erange').value=i;
  $('eventinfo').textContent=`事件回放 ${i+1}/${eventCount} · `+eventLabel(i);
  $('eplay').textContent=eventReplayPlaying?'⏸':'▶';
  prefetchEventFrame(i+1); prefetchEventFrame(i+2);
  try{
    const url=await getEventFrame(i);
    if(eventReplayIdx!==i) return;
    const old=efCurrentURL;
    efCurrentURL=url;
    setBoard(url);
    const img=$('brd');
    if(img.decode){ try{ await img.decode(); }catch(e){} }
    if(old && old!==url && !efCache.has(i)) {
      for(const u of efCache.values()){ if(u===old) return; }
      URL.revokeObjectURL(old);
    }
  }catch(e){
    if(eventReplayIdx===i) $('eventinfo').textContent=`事件回放 ${i+1}/${eventCount} · 加载失败: ${e}`;
  }
}
function stopEventTimer(){ if(eventReplayTimer){clearTimeout(eventReplayTimer);eventReplayTimer=null;} }
function pauseEventReplay(){ eventReplayPlaying=false; eventPlayToken++; stopEventTimer(); $('eplay').textContent='▶'; }
function eventDelay(){
  const sp=parseFloat($('espeed').value)||1;
  return 100/sp;
}
function scheduleEventNext(token){
  stopEventTimer();
  if(token!==eventPlayToken || !eventReplayPlaying || !eventReplayMode) return;
  if(eventReplayIdx>=eventCount-1){ eventReplayPlaying=false; $('eplay').textContent='▶'; return; }
  prefetchEventFrame(eventReplayIdx+1); prefetchEventFrame(eventReplayIdx+2); prefetchEventFrame(eventReplayIdx+3);
  eventReplayTimer=setTimeout(async()=>{
    eventReplayTimer=null;
    if(token!==eventPlayToken || !eventReplayPlaying || !eventReplayMode) return;
    if(eventReplayIdx>=eventCount-1){ eventReplayPlaying=false; $('eplay').textContent='▶'; return; }
    await showEventFrame(eventReplayIdx+1);
    if(token!==eventPlayToken) return;
    scheduleEventNext(token);
  }, eventDelay());
}
function enterEventReplay(){
  if(replayMode){
    pauseReplay(); replayMode=false;
    $('rlive').className='pill'; updateReplayBar();
  }
  eventReplayMode=true;
  $('elive').className='pill on';
}
function playPauseEvent(){
  if(!eventCount) return;
  if(eventReplayPlaying){ pauseEventReplay(); return; }
  if(!eventReplayMode){ enterEventReplay(); eventReplayIdx=0; }
  else if(eventReplayIdx>=eventCount-1){ eventReplayIdx=0; }
  eventReplayPlaying=true;
  const token=++eventPlayToken;
  $('eplay').textContent='⏸';
  showEventFrame(eventReplayIdx).then(()=>{ if(token===eventPlayToken) scheduleEventNext(token); });
}
function exitEventReplay(){
  eventReplayPlaying=false; eventPlayToken++; stopEventTimer(); eventReplayMode=false;
  $('eplay').textContent='▶'; $('elive').className='pill';
  updateBoard(); updateLiveBadge(); updateReplayBar(); updateEventBar();
}
function wireEventReplay(){
  $('eplay').onclick=playPauseEvent;
  $('efirst').onclick=()=>{ if(!eventCount) return; enterEventReplay(); pauseEventReplay(); showEventFrame(0); };
  $('eprev').onclick=()=>{ if(!eventCount) return; enterEventReplay(); pauseEventReplay(); showEventFrame(eventReplayIdx-1); };
  $('enext').onclick=()=>{ if(!eventCount) return; enterEventReplay(); pauseEventReplay(); showEventFrame(eventReplayIdx+1); };
  $('elast').onclick=()=>{ if(!eventCount) return; enterEventReplay(); pauseEventReplay(); showEventFrame(eventCount-1); };
  $('erange').oninput=e=>{
    if(!eventCount) return;
    enterEventReplay(); pauseEventReplay();
    eventReplayIdx=Math.max(0,Math.min(eventCount-1,+e.target.value));
    $('eventinfo').textContent=`事件回放 ${eventReplayIdx+1}/${eventCount} · `+eventLabel(eventReplayIdx);
    if(erangeTimer){ clearTimeout(erangeTimer); erangeTimer=null; }
    erangeTimer=setTimeout(()=>{ erangeTimer=null; showEventFrame(eventReplayIdx); }, 120);
  };
  $('espeed').onchange=()=>{ if(eventReplayPlaying) scheduleEventNext(eventPlayToken); };
  $('elive').onclick=exitEventReplay;
}
async function tickState(){
  try{
    const s=await (await fetch('/state.json',{cache:'no-store'})).json();
    stateInfo=s;
    $('dot').style.background = s.ok ? '#3ddc84' : '#f0b429';
    $('status').textContent = `${s.parts.length} parts · ${s.nets.length} nets · ${s.event_count} events`;
    $('route').textContent = s.routed ? 'routed ✓' : 'not routed';
    $('route').className = 'pill ' + (s.routed ? 'ok' : 'bad');
    $('state').textContent = JSON.stringify({board:s.board_size,places:s.places,files:s.files},null,1);
    const ev=await (await fetch('/events.json',{cache:'no-store'})).text();
    if(ev!==prev){
      prev=ev;
      clearEventFrameCache();
      $('events').textContent=ev.split('\n').map((l,i)=>i+': '+l).join('\n');$('events').scrollTop=1e9;
      const arr=[];
      for(const line of ev.split('\n')){ if(!line.trim()) continue; try{ arr.push(JSON.parse(line)); }catch(e){} }
      eventList=arr; eventCount=arr.length;
      if(eventReplayMode){
        if(eventCount){ eventReplayIdx=Math.max(0,Math.min(eventCount-1,eventReplayIdx)); showEventFrame(eventReplayIdx); }
        else exitEventReplay();
      }
      updateEventBar();
    }
    const sig=JSON.stringify(s.mtimes||{});
    if(sig!==tickState.sig){tickState.sig=sig;
      $('sch').src='/file/schematic.png?t='+Date.now();
    }
    updateBoard();
    if(Date.now()-lastHistCheck>1500){ lastHistCheck=Date.now(); loadHistory(); }
  }catch(e){$('status').textContent='viewer error: '+e;}
  setTimeout(tickState,2000);
}
async function tickLive(){
  try{
    const r=await fetch('/live.json',{cache:'no-store'});
    if(r.ok){
      const li=await r.json();
      const changed=!liveInfo || li.seq!==liveInfo.seq || li.done!==liveInfo.done || li.gen!==liveInfo.gen;
      liveInfo=li;
      if(changed){
        if(!replayMode) updateBoard();
        if(Date.now()-lastHistCheck>500){ lastHistCheck=Date.now(); loadHistory(); }
      }
      updateLiveBadge();
    } else {
      if(liveInfo!==null){ liveInfo=null; if(!replayMode) updateBoard(); }
      updateLiveBadge();
    }
  }catch(e){}
  setTimeout(tickLive,150);
}
wireReplay(); wireEventReplay(); tickState(); tickLive(); loadHistory();
</script></body></html>"#;

fn content_type(p: &str) -> &'static str {
    match p.rsplit('.').next().unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "zip" => "application/zip",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn respond(stream: &mut TcpStream, code: &str, ct: &str, body: &[u8]) {
    respond_encoded(stream, code, ct, None, body);
}

fn respond_encoded(stream: &mut TcpStream, code: &str, ct: &str, encoding: Option<&str>, body: &[u8]) {
    let mut head = format!(
        "HTTP/1.1 {}\r\nContent-Type: {}\r\n",
        code, ct
    );
    if let Some(enc) = encoding {
        head.push_str(&format!("Content-Encoding: {}\r\n", enc));
    }
    head.push_str(&format!(
        "Content-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    ));
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

fn state_json(dir: &Path) -> String {
    let evs = project::load_events(dir);
    let st = project::State::from_events(&evs);
    let out = project::outdir_of(dir);
    let mut files = Vec::new();
    let mut mtimes = serde_json::Map::new();
    for f in ["schematic.svg", "schematic.png", "schematic.kicad_sch", "board.kicad_pcb", "board.svg", "board.png", "board_fab.zip"] {
        let p = out.join(f);
        if let Ok(m) = std::fs::metadata(&p) {
            files.push(f.to_string());
            if let Ok(t) = m.modified() {
                let secs = t.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
                mtimes.insert(f.to_string(), json!(secs));
            }
        }
    }
    json!({
        "ok": true,
        "parts": st.parts.iter().map(|p| json!({"ref": p.reference, "value": p.value, "footprint": p.footprint})).collect::<Vec<_>>(),
        "nets": st.nets.iter().map(|(n, pins)| json!({"name": n, "pins": pins})).collect::<Vec<_>>(),
        "board_size": st.board_size.map(|(w, h)| json!([w, h])),
        "places": st.places.iter().map(|(r, x, y, rot)| json!({"ref": r, "x": x, "y": y, "rot": rot})).collect::<Vec<_>>(),
        "routed": st.routed,
        "event_count": evs.len(),
        "files": files,
        "mtimes": mtimes,
    })
    .to_string()
}

fn events_json(dir: &Path) -> String {
    let evs = project::load_events(dir);
    evs.iter().map(|e| serde_json::to_string(e).unwrap()).collect::<Vec<_>>().join("\n")
}

#[derive(Default)]
struct EventReplayCache {
    sig: String,
    frames: std::collections::HashMap<usize, Vec<u8>>,
}

fn xml_esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn trunc_chars(s: &str, n: usize) -> String {
    let t: String = s.chars().take(n).collect();
    if s.chars().count() > n { t + "…" } else { t }
}

fn event_short(ev: &project::Event) -> String {
    let v = match serde_json::to_value(ev) {
        Ok(v) => v,
        Err(_) => return String::new(),
    };
    let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
    let n = |k: &str| {
        v.get(k)
            .and_then(|x| x.as_f64())
            .map(|x| format!("{}", x))
            .unwrap_or_default()
    };
    match v.get("op").and_then(|x| x.as_str()).unwrap_or("") {
        "part_add" => format!("part_add {} ({})", s("reference"), s("value")),
        "part_remove" => format!("part_remove {}", s("reference")),
        "net_set" => format!(
            "net_set {} ({} pins)",
            s("name"),
            v.get("pins").and_then(|p| p.as_array()).map(|a| a.len()).unwrap_or(0)
        ),
        "net_remove" => format!("net_remove {}", s("name")),
        "board" => format!("board {}×{} mm", n("width"), n("height")),
        "place" => format!("place {} @ ({}, {})", s("reference"), n("x"), n("y")),
        "pour" => format!("pour {}", s("net")),
        "pour_remove" => format!("pour_remove {}", s("net")),
        "track_add" => format!("track_add {} {}", s("net"), s("layer")),
        "via_add" => format!("via_add {} ({}, {})", s("net"), n("x"), n("y")),
        "pad_edit" => format!("pad_edit {}", s("reference")),
        "routed" => "routed".to_string(),
        _ => s("op"),
    }
}

fn placeholder_svg(i: usize, total: usize, label: &str, err: &str) -> String {
    let l = xml_esc(&trunc_chars(label, 140));
    let e = xml_esc(&trunc_chars(err.lines().next().unwrap_or(err), 140));
    format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 900 360\" width=\"900\" height=\"360\">\n\
         <rect width=\"900\" height=\"360\" fill=\"#0a0b0d\"/>\n\
         <text x=\"30\" y=\"60\" fill=\"#e9d84a\" font-family=\"monospace\" font-size=\"22\">事件回放 {}/{} · 前序状态尚不能生成板图</text>\n\
         <text x=\"30\" y=\"110\" fill=\"#dde3ee\" font-family=\"monospace\" font-size=\"16\">{}</text>\n\
         <text x=\"30\" y=\"160\" fill=\"#f2a0a0\" font-family=\"monospace\" font-size=\"14\">{}</text>\n\
         </svg>\n",
        i + 1,
        total,
        l,
        e
    )
}

fn query_usize(query: &str, key: &str) -> Option<usize> {
    for kv in query.split('&') {
        if let Some((k, v)) = kv.split_once('=') {
            if k == key {
                return v.parse().ok();
            }
        }
    }
    None
}

/// Render the board state after applying events 0..=i (gzip-compressed SVG),
/// cached by event-log signature.
fn event_frame(dir: &Path, lib: &SymLib, cache: &mut EventReplayCache, i: usize) -> Result<Vec<u8>, String> {
    let evs = project::load_events(dir);
    if evs.is_empty() {
        return Err("no events".to_string());
    }
    if i >= evs.len() {
        return Err(format!("event index {} out of range (0..{})", i, evs.len() - 1));
    }
    let meta = std::fs::metadata(project::events_path(dir)).ok();
    let mtime = meta
        .as_ref()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let len = meta.as_ref().map(|m| m.len()).unwrap_or(0);
    let sig = format!("{}:{}:{}", evs.len(), mtime, len);
    if cache.sig != sig {
        cache.sig = sig;
        cache.frames.clear();
    }
    if let Some(gz) = cache.frames.get(&i) {
        return Ok(gz.clone());
    }
    let mut st = project::State::default();
    for ev in evs.iter().take(i + 1) {
        st.apply(ev);
    }
    let svg = match project::board_data(&st, lib) {
        Ok(data) => crate::render_pcb::board_svg(&data),
        Err(err) => {
            let label = event_short(&evs[i]);
            placeholder_svg(i, evs.len(), &label, &err)
        }
    };
    let gz = crate::raster::gzip(svg.as_bytes());
    if cache.frames.len() < 4096 {
        cache.frames.insert(i, gz.clone());
    }
    Ok(gz)
}

fn handle(mut stream: TcpStream, dir: &Path, lib: &SymLib, cache: &mut EventReplayCache) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let mut buf = [0u8; 4096];
    let n = match stream.read(&mut buf) {
        Ok(n) if n > 0 => n,
        _ => return,
    };
    let req = String::from_utf8_lossy(&buf[..n]);
    let target = req.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("/");
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let out = project::outdir_of(dir);
    match path {
        "/" => respond(&mut stream, "200 OK", "text/html; charset=utf-8", PAGE.as_bytes()),
        "/state.json" => respond(&mut stream, "200 OK", "application/json", state_json(dir).as_bytes()),
        "/events.json" => respond(&mut stream, "200 OK", "text/plain; charset=utf-8", events_json(dir).as_bytes()),
        "/live.json" => match std::fs::read(out.join("live.json")) {
            Ok(data) => respond(&mut stream, "200 OK", "application/json", &data),
            Err(_) => respond(&mut stream, "404 Not Found", "text/plain", b"no live session"),
        },
        "/live.svg" => match std::fs::read(out.join("live.svg")) {
            Ok(data) => respond(&mut stream, "200 OK", "image/svg+xml", &data),
            Err(_) => respond(&mut stream, "404 Not Found", "text/plain", b"no live frame"),
        },
        "/event_frame.svg" => {
            let Some(i) = query_usize(query, "i") else {
                respond(&mut stream, "400 Bad Request", "text/plain", b"missing or bad i");
                return;
            };
            match event_frame(dir, lib, cache, i) {
                Ok(data) => respond_encoded(&mut stream, "200 OK", "image/svg+xml", Some("gzip"), &data),
                Err(e) => respond(&mut stream, "404 Not Found", "text/plain", e.as_bytes()),
            }
        }
        "/history.jsonl" => {
            let data = std::fs::read(out.join("live_history").join("history.jsonl")).unwrap_or_default();
            respond(&mut stream, "200 OK", "application/x-ndjson; charset=utf-8", &data);
        }
        p if p.starts_with("/history/") => {
            let name = p.trim_start_matches("/history/");
            if name.is_empty() || name.contains('/') || name.contains("..") || !name.ends_with(".svgz") {
                respond(&mut stream, "400 Bad Request", "text/plain", b"bad frame name");
                return;
            }
            let fp = out.join("live_history").join("frames").join(name);
            match std::fs::read(&fp) {
                Ok(data) => respond_encoded(&mut stream, "200 OK", "image/svg+xml", Some("gzip"), &data),
                Err(_) => respond(&mut stream, "404 Not Found", "text/plain", b"no history frame"),
            }
        }
        p if p.starts_with("/file/") => {
            let name = p.trim_start_matches("/file/");
            // only plain names inside out/ are servable
            if name.contains('/') || name.contains("..") {
                respond(&mut stream, "400 Bad Request", "text/plain", b"bad name");
                return;
            }
            let fp = out.join(name);
            if fp.is_file() {
                match std::fs::read(&fp) {
                    Ok(data) => respond(&mut stream, "200 OK", content_type(name), &data),
                    Err(_) => respond(&mut stream, "500 Internal Server Error", "text/plain", b"read error"),
                }
            } else if name == "schematic.png" && out.join("schematic.svg").is_file() {
                // render on demand
                let png = out.join("schematic.png");
                let ok = crate::raster::svg_file_to_png(&out.join("schematic.svg"), &png, 1600, [255, 255, 255]).is_ok();
                if ok {
                    let _ = lib;
                    match std::fs::read(&png) {
                        Ok(data) => respond(&mut stream, "200 OK", "image/png", &data),
                        Err(_) => respond(&mut stream, "500 Internal Server Error", "text/plain", b"read error"),
                    }
                } else {
                    respond(&mut stream, "404 Not Found", "text/plain", b"no schematic png");
                }
            } else {
                respond(&mut stream, "404 Not Found", "text/plain", b"not found");
            }
        }
        _ => respond(&mut stream, "404 Not Found", "text/plain", b"not found"),
    }
}

pub fn serve(dir: PathBuf, bind: &str, port: u16, _lib: SymLib) -> Result<(), String> {
    std::fs::create_dir_all(&dir).map_err(|e| format!("create {}: {}", dir.display(), e))?;
    let addr = format!("{}:{}", bind, port);
    let listener = TcpListener::bind(&addr).map_err(|e| format!("bind {}: {}", addr, e))?;
    eprintln!("sculta-pcb viewer: http://{}/  (workspace {})", addr, dir.display());
    let mut cache = EventReplayCache::default();
    for stream in listener.incoming().flatten() {
        handle(stream, &dir, &_lib, &mut cache);
    }
    Ok(())
}
