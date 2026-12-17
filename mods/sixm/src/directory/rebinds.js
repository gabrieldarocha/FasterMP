(() => {
'use strict';
const $=id=>document.getElementById(id), root=$('rebinds'), body=$('bindRows'), status=$('bindStatus');
let model=null,draft=[],pending=false,epoch=0,voiceSaved=null,section='voice';
// The row waiting for a key to be pressed.
let listening=null,ctrl=0;
// The row waiting for a press on a wheel or joystick.
let wheelWait=null;
// The talk key as shown in hints.
function showTalk(){
  const row=draft.find(r=>r.id==='talk');if(!row)return;
  const name=row.key||!row.pad?named(keysFor(row),row.key):named(model.pads,row.pad);
  document.querySelectorAll('[data-talk-key]').forEach(el=>{el.textContent=name;});
}
const named=(list,id)=>list.find(x=>x[0]===id)?.[1]||'Unbound';
const keysFor=row=>model.holdKeys?.[row.id]||model.keys;
const voiceFields=['voiceEnabled','voiceHot','voiceNoise','voiceMic','voiceOutput'];
function fill(id,min,max,defaultValue){
  const picker=$(id);picker.replaceChildren();
  for(let n=min;n<=max;n+=25){
    const option=document.createElement('option');option.value=n;option.textContent=n+'%'+(n===defaultValue?' (default)':'');
    picker.append(option);
  }
}
const voiceSnapshot=()=>({hotMic:$('voiceHot').checked,enabled:$('voiceEnabled').value==='on',noiseSuppression:$('voiceNoise').value==='on',mic:Number($('voiceMic').value),output:Number($('voiceOutput').value)});
const voiceDirty=()=>!!voiceSaved&&Object.entries(voiceSnapshot()).some(([key,value])=>value!==voiceSaved[key]);
function loadVoice(p){
  $('voiceHot').checked=p.hotMic===true;$('voiceEnabled').value=p.enabled?'on':'off';$('voiceNoise').value=p.noiseSuppression===false?'off':'on';$('voiceMic').value=p.mic;$('voiceOutput').value=p.output;
}
function selectSection(next){
  listen(null);section=next;
  for(const [key,button,panel] of [['voice','voiceTab','voicePanel'],['controls','controlsTab','controlsPanel']]){
    $(button).setAttribute('aria-pressed',String(next===key));$(panel).hidden=next!==key;
  }
  text(next==='voice'?'Voice settings are saved on this PC.':'Click a key, then press the one you want. It is saved at once.');
  buttons();
}
function text(message){status.textContent=message;}
function buttons(){ $('bindReset').disabled=pending;$('voiceSave').disabled=pending||!voiceDirty();$('voiceReset').disabled=pending||!voiceSaved;$('voiceTab').disabled=!voiceSaved||pending;$('controlsTab').disabled=pending;for(const id of voiceFields)$(id).disabled=pending||!voiceSaved;
  $('voiceHot').disabled ||= $('voiceEnabled').value!=='on';
  $('voiceHint').textContent=$('voiceHot').checked&&$('voiceEnabled').value==='on'?'Hot mic is on: players near you hear you when you speak.':'Hold the talk key to speak.';
}
function draw(){
  body.replaceChildren();let group;
  for(const row of draft){
    if(group!==row.group){group=row.group;const heading=document.createElement('h2');heading.textContent=group;body.append(heading);}
    const line=document.createElement('div');line.className='bindRow';
    const label=document.createElement('label');label.textContent=row.label;label.htmlFor='key-'+row.id;line.append(label);
    const cell=document.createElement('div');cell.className='bindKey';
    const key=document.createElement('button');key.type='button';key.id='key-'+row.id;key.className='bindPick';
    key.textContent=named(keysFor(row),row.key);key.setAttribute('aria-label',row.label+' (Keyboard): '+key.textContent);
    key.onclick=()=>{if(!pending)listen(row);};
    const clear=document.createElement('button');clear.type='button';clear.className='bindClear';clear.textContent='×';
    clear.title='No key';clear.setAttribute('aria-label',row.label+': no key');clear.tabIndex=-1;clear.hidden=!row.key;
    clear.onclick=()=>{listen(null);void assign(row,'key',0);};
    cell.append(key,clear);line.append(cell);
    const picker=document.createElement('select');picker.id='pad-'+row.id;picker.className='bindPick';
    picker.setAttribute('aria-label',row.label+' (Controller)');
    for(const [id,name] of model.pads){const option=document.createElement('option');option.value=id;option.textContent=name;picker.append(option);}
    picker.value=row.pad;picker.onchange=()=>void assign(row,'pad',Number(picker.value));
    line.append(picker);
    const wcell=document.createElement('div');wcell.className='bindKey';
    const wheel=document.createElement('button');wheel.type='button';wheel.id='wheel-'+row.id;wheel.className='bindPick';
    wheel.textContent=wheelWait===row?'Press it on the wheel…':(row.wheel||'None');wheel.classList.toggle('listening',wheelWait===row);
    wheel.setAttribute('aria-label',row.label+' (Wheel or joystick): '+wheel.textContent);
    wheel.onclick=()=>{if(wheelWait===row)wheelStop();else if(!pending&&!wheelWait)void wheelListen(row);};
    const wclear=document.createElement('button');wclear.type='button';wclear.className='bindClear';wclear.textContent='×';
    wclear.title='No wheel input';wclear.setAttribute('aria-label',row.label+': no wheel input');wclear.tabIndex=-1;wclear.hidden=!row.wheel||row.wheel==='None';
    wclear.onclick=()=>{wheelStop(true);void assign(row,'wheel',0);};
    wcell.append(wheel,wclear);line.append(wcell);
    body.append(line);
  }
  buttons();
}
// Waits for a key for `row`; null stops waiting.
function listen(row){
  if(listening){
    const key=$('key-'+listening.id);
    if(key){key.textContent=named(keysFor(listening),listening.key);key.classList.remove('listening');}
  }
  clearTimeout(ctrl);listening=row;if(!row)return;
  const key=$('key-'+row.id);key.textContent='Press a key…';key.classList.add('listening');key.focus();
  text(row.label+': press a key'+(model.holdKeys?.[row.id]?' or a mouse button':'')+(row.id==='back'?'.':'. Esc keeps the one it has.'));
}
// A pressed key as Windows numbers it, left and right apart.
const SIDES={ControlLeft:0xA2,ControlRight:0xA3,ShiftLeft:0xA0,ShiftRight:0xA1,AltLeft:0xA4,AltRight:0xA5};
const MOUSE={1:4,3:5,4:6};
function heard(code,name){
  const row=listening;if(!row)return;
  if(!keysFor(row).some(k=>k[0]===code)){
    text((name||'That key')+' can’t be used for '+row.label.toLowerCase()+'. Press another, or Esc.');return;
  }
  listen(null);void assign(row,'key',code);
}
async function assign(row,field,value){
  if(row[field]===value){text(row.label+' stays as it was.');return;}
  const reply=await request('binding-set',{id:row.id,field,value});
  if(!model)return;
  if(reply)takeRows(reply);
  redraw(field+'-'+row.id);
  if(reply){showTalk();text(reply.note||'Saved.');}
}
function takeRows(reply){for(const now of reply.rows||[]){const r=draft.find(x=>x.id===now.id);if(r){r.key=now.key;r.pad=now.pad;r.wheel=now.wheel;}}}
// Waits for a press on a wheel or joystick for `row`: SixM hears it, binds
// and saves it, and is asked every so often whether it has.
async function wheelListen(row){
  listen(null);
  if(!await request('wheel-listen',{id:row.id}))return;
  wheelWait=row;redraw('wheel-'+row.id);
  text(row.label+': press a button or a hat, or push a stick, on your wheel or joystick. Esc keeps the one it has.');
  while(wheelWait===row&&model){
    await new Promise(done=>setTimeout(done,150));
    if(wheelWait!==row||!model)return;
    if(pending)continue;
    const reply=await request('wheel-heard');
    if(wheelWait!==row)return;
    if(reply&&reply.waiting)continue;
    wheelWait=null;
    if(reply)takeRows(reply);
    redraw('wheel-'+row.id);
    if(reply){showTalk();text(reply.note||'Saved.');}
    return;
  }
}
// `quiet`: something else is said instead.
function wheelStop(quiet){
  const row=wheelWait;if(!row)return;
  wheelWait=null;void fetch('/wheel-stop',{method:'POST',headers:{'Content-Type':'application/json'},body:'{}'}).catch(()=>{});
  redraw('wheel-'+row.id);if(!quiet)text(row.label+' stays as it was.');
}
function redraw(focus){const top=body.scrollTop;draw();body.scrollTop=top;$(focus)?.focus({preventScroll:true});}
async function request(route,data={}){
  if(pending)return false;
  pending=true;const same=++epoch;buttons();
  try{
    const res=await fetch('/'+route,{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify(data)});
    const reply=await res.json();
    if(same!==epoch||!model)return false;
    if(!reply?.ok){text(reply?.error||'Could not apply changes.');return false;}
    return reply;
  }catch(_){if(same===epoch)text('Could not reach SixM. Try again.');return false;}
  finally{if(same===epoch){pending=false;buttons();}}
}
$('bindReset').onclick=async()=>{
  listen(null);
  const rows=draft.map(r=>({id:r.id,key:r.defaultKey,pad:r.defaultPad}));
  if(await request('bindings-save',{rows})){
    for(const r of draft){r.key=r.defaultKey;r.pad=r.defaultPad;}
    redraw('bindReset');showTalk();text('Your controls are back to the defaults.');
  }
};
function close(){void request('close');}
$('bindCancel').onclick=close;$('settingsClose').onclick=close;
$('voiceTab').onclick=()=>selectSection('voice');$('controlsTab').onclick=()=>selectSection('controls');
for(const id of voiceFields)$(id).onchange=()=>{text('Unsaved voice settings');buttons();};
$('talkChange').onclick=()=>{
  selectSection('controls');
  const row=draft.find(r=>r.id==='talk');if(!row)return;
  listen(row);$('key-talk').scrollIntoView({block:'center'});
};
$('voiceSave').onclick=async()=>{
  if(!voiceDirty())return;
  const payload=voiceSnapshot();
  if(await request('voice-save',{...payload,previousHot:voiceSaved.hotMic})){voiceSaved=payload;text('Voice settings saved.');buttons();}
};
$('voiceReset').onclick=()=>{loadVoice(model.voice.defaults);text('Defaults selected. Save to apply them.');buttons();};
window.addEventListener('keydown',e=>{
  if(root.hidden)return;
  if(wheelWait&&e.code==='Escape'){e.preventDefault();e.stopImmediatePropagation();if(!e.repeat)wheelStop();return;}
  if(listening){
    e.preventDefault();e.stopImmediatePropagation();if(e.repeat)return;
    if(e.code==='Escape'&&listening.id!=='back'){const was=listening;listen(null);text(was.label+' stays as it was.');return;}
    clearTimeout(ctrl);
    const code=SIDES[e.code]||e.keyCode,name=e.key.length===1?e.key.toUpperCase():e.key;
    // Alt Gr comes as Ctrl and then Alt: wait for the second.
    if(e.code==='ControlLeft')ctrl=setTimeout(()=>heard(code,'Ctrl'),60);else heard(code,name);
    return;
  }
  if(e.isComposing)return;
  if(e.target?.matches?.('#rebinds select')&&(e.key==='Enter'||e.key===' '||e.key==='F4'||e.altKey&&e.key==='ArrowDown')){
    e.preventDefault();e.stopImmediatePropagation();window.SixMPad?.pick(e.target);return;
  }
  if(e.key!=='Escape'||document.querySelector('[role=dialog]'))return;
  e.preventDefault();e.stopImmediatePropagation();if(!e.repeat)close();
},true);
// A browser's own list is a window of its own over the game, and goes when the
// game takes the focus: these open inside the page instead.
root.addEventListener('mousedown',e=>{
  if(listening&&!(e.button===0&&e.target===$('key-'+listening.id))){
    if(MOUSE[e.button]&&model.holdKeys?.[listening.id]){e.preventDefault();e.stopPropagation();heard(MOUSE[e.button]);return;}
    const was=listening;listen(null);text(was.label+' stays as it was.');
  }
  if(e.button===0&&e.target.matches?.('select')&&!e.target.disabled&&window.SixMPad){
    e.preventDefault();window.SixMPad.pick(e.target);
  }
},true);
for(const type of ['mouseup','auxclick'])root.addEventListener(type,e=>{if(e.button===3||e.button===4)e.preventDefault();},true);
window.addEventListener('blur',()=>{if(listening){const was=listening;listen(null);text(was.label+' stays as it was.');}});
window.SixMPad?.bind(root,{
  preferred:()=>$(section==='voice'?'voiceTab':'controlsTab'),back:close,
  handle(action,active){
    if(listening){
      if(action==='back'){const was=listening;listen(null);text(was.label+' stays as it was.');}
      return true;
    }
    if(wheelWait){if(action==='back')wheelStop();return true;}
    const tabs=[$('voiceTab'),$('controlsTab'),$('settingsClose')].filter(el=>!el.disabled);
    if(tabs.includes(active)&&(action==='left'||action==='right')){
      tabs[(tabs.indexOf(active)+(action==='right'?1:tabs.length-1))%tabs.length]?.focus();
      return true;
    }
    if(section==='voice'){
      const fields=[$('talkChange'),...voiceFields.map($),$('voiceReset'),$('voiceSave')].filter(el=>!el.disabled);
      if(action==='up'||action==='down'){
        const i=fields.indexOf(active);
        if(i<0){if(action==='down')fields[0]?.focus();}
        else if(i===0&&action==='up')$('voiceTab').focus();
        else fields[i+(action==='down'?1:-1)]?.focus();
        return true;
      }
      if(active?.tagName==='SELECT'&&(action==='left'||action==='right')){
        const i=Math.min(active.options.length-1,Math.max(0,active.selectedIndex+(action==='right'?1:-1)));
        if(i!==active.selectedIndex){active.selectedIndex=i;active.dispatchEvent(new Event('change'));}
        return true;
      }
      if(action==='secondary'&&!$('voiceSave').disabled){$('voiceSave').click();return true;}
      return false;
    }
    if(action==='up'||action==='down'){
      const select=[...body.querySelectorAll('.bindPick')],i=select.indexOf(active);
      // Three a row: the key, the controller's and the wheel's.
      if(i<0){if(action==='down')select[0]?.focus();}else if(i<3&&action==='up')$('controlsTab').focus();else if(i+(action==='down'?3:-3)>=select.length)$('bindCancel').focus();
      else {const el=select[Math.max(i%3,i+(action==='down'?3:-3))];el?.focus();el?.scrollIntoView({block:'nearest'});}
      return true;
    }
    return false;
  },
});
Object.defineProperty(window,'SixMRebinds',{value:Object.freeze({
  show(data){
    if(!Array.isArray(data.rows)||!Array.isArray(data.keys)||!Array.isArray(data.pads))return;
    // The page has what it saved itself; an echo changes nothing.
    if(model&&!root.hidden)return;
    model=data;draft=data.rows.map(r=>({...r}));pending=false;epoch++;
    voiceSaved=data.voice?.current||null;
    // The levels the game allows; the numbers after ?? are for a game that doesn't say.
    if(voiceSaved){const l=data.voice.levels;fill('voiceMic',l?.mic?.[0]??50,l?.mic?.[1]??150,data.voice.defaults.mic);fill('voiceOutput',l?.output?.[0]??0,l?.output?.[1]??150,data.voice.defaults.output);loadVoice(voiceSaved);}
    showTalk();draw();body.scrollTop=0;selectSection(voiceSaved&&!data.controlsFirst?'voice':'controls');
    $(section==='voice'?'voiceTab':'controlsTab').focus();
  },
  hide(){listen(null);wheelWait=null;model=null;draft=[];voiceSaved=null;pending=false;epoch++;body.replaceChildren();},
})});
})();