const assert=require('node:assert/strict'),fs=require('node:fs'),os=require('node:os'),path=require('node:path');
const {spawnSync}=require('node:child_process');
const exe=process.argv[2];
if(!exe)throw Error('Pass the path to Chromium or Chrome.');
const root=path.resolve(__dirname,'..'), read=(p)=>fs.readFileSync(path.join(root,p),'utf8');
const tmp=fs.mkdtempSync(path.join(os.tmpdir(),'sixm-pad-smoke-'));
const bridge=read('crates/sixm-nui-host/src/bridge.js')
  .replace('__RESOURCE_NAME__','"smoke"').replace('__RESOURCE_ORIGIN__','location.origin')
  // Replace only transport. The controller bridge and actual menu scripts run unchanged.
  .replace('window.fetch = async function(input, init) {','window.fetch = async function(input, init) { return window._handle(input,init);');
const common=String.raw`
const by=id=>document.getElementById(id), sent=[];
window._handle=async(route,init)=>{sent.push([route,JSON.parse(init.body)]);return {ok:true,json:async()=>({ok:true})};};
const post=data=>dispatchEvent(new MessageEvent('message',{data}));
const pad=action=>post({type:'sixm-controller',action});
const assert=(x,message)=>{if(!x)throw Error(message);};
`;
function check(entry,body,label){
  const base=path.posix.dirname(entry);
  const inline=read(entry)
    .replace(/<link rel="stylesheet" href="([^"]+)">/g,(_,s)=>'<style>'+read(base+'/'+s)+'</style>')
    .replace(/<script defer src="([^"]+)"><\/script>/g,(_,s)=>'<script>'+ 'document.addEventListener("DOMContentLoaded",()=>{'+read(base+'/'+s)+'\n});</script>')
    .replace('</body>','<script>'+bridge+'\n'+common+'\n'+
      'document.addEventListener("DOMContentLoaded",async()=>{try{'+body+
      '\n document.body.dataset.result="PASS";}catch(e){document.body.dataset.result=e.message;}});</script></body>');
  const p=path.join(tmp,label+'.html');fs.writeFileSync(p,inline);
  const result=spawnSync(exe,['--headless','--disable-gpu','--no-first-run','--no-default-browser-check','--disable-background-networking','--user-data-dir='+path.join(tmp,label),'--virtual-time-budget=1500','--dump-dom',require('node:url').pathToFileURL(p).href],{encoding:'utf8',timeout:25000,windowsHide:true});
  if(result.error)throw result.error;
  if(!/<body[^>]*data-result="PASS"/.test(result.stdout))throw Error(label+': '+(result.stdout.match(/<body[^>]*>/)?.[0]||result.stderr));
  console.log(label+': passed');
}
try{
check('apps/sixm-server/resources/peds/ui/index.html',`
const page={action:'sixm-mod-menu:show',page:'SixM menu',cursor:'entry-1',
  rows:[{id:'entry-1',label:'Vehicles',kind:'button'},{id:'entry-2',label:'Characters',kind:'button'}]};
post({...page,revision:1});
pad('down');
assert(document.activeElement.dataset.id==='entry-2','Pad selects the second action');
post({...page,revision:2,rows:[...page.rows,{id:'entry-3',label:'SixM settings',kind:'button'}]});
assert(document.activeElement.dataset.id==='entry-2','Delayed policy must not change focus');
assert(document.activeElement.matches('button.row')&&!document.querySelector('.row button'),'The whole row is the button');
pad('accept');
assert(sent.length===1 && sent[0][1].id==='entry-2','Accept must keep the highlighted action');
await new Promise(r=>setTimeout(r,10));
post({...page,revision:3,rows:[page.rows[0],{id:'entry-4',label:'Characters',kind:'button'},...page.rows.slice(1)]});
assert(document.activeElement.dataset.id==='entry-2','A row added above, even with the same name, must not change what is chosen');
const before=sent.length;
post({...page,revision:31,rows:[page.rows[0],{id:'entry-4',label:'Characters',kind:'button'}]});
assert(!document.activeElement.dataset.id,'When the chosen row is gone, nothing is chosen');
pad('accept');assert(sent.length===before,'Accept must not start another row instead');
pad('down');assert(document.activeElement.dataset.id==='entry-1','Moving chooses again');
post({...page,page:'Characters',canBack:true,cursor:'entry-1',revision:40});
assert(document.activeElement.dataset.id==='entry-1'&&!by('back').hidden,'A new list starts at its own row, with a way back');
document.querySelector('[data-id=entry-2] .name').click();
assert(sent.at(-1)[1].id==='entry-2','A click anywhere in the row counts');
await new Promise(r=>setTimeout(r,10));
pad('back');assert(sent.at(-1)[1].action==='back','B goes back');
await new Promise(r=>setTimeout(r,10));
post({...page,revision:41});assert(document.activeElement.dataset.id==='entry-1','Back chooses the row it came from');
post({...page,page:'Trips',screen:7,cursor:'entry-1',revision:42});
const open=sent.length;
post({...page,screen:1,cursor:'none',revision:43});
pad('accept');assert(sent.length===open&&!document.activeElement.dataset.id,'When the open page is gone, Accept must not start a row of the main list');
pad('down');assert(document.activeElement.dataset.id==='entry-1','Moving chooses again');
`,'peds-delayed-policy');
check('examples/nui_mod_menu/ui/index.html',`
post({action:'sixm-mod-menu:show',revision:1,page:'Preferences',rows:[
{id:'section',label:'General',kind:'section'},
{id:'off',label:'Disabled',kind:'button',disabled:true},
{id:'scale',kind:'slider',label:'Scale',min:75,max:125,step:5,value:100},
{id:'name',kind:'text',label:'Name',value:'Trai',maxLength:16}
]});
assert(document.activeElement.dataset.id==='scale','Initial focus must skip disabled/static rows');
pad('up');assert(document.activeElement.dataset.id==='scale','D-pad Up must stop at the first row');
pad('right');
assert(sent[0]?.[1]?.value===105,'Slider must send 105, pad='+Boolean(window.SixMPad)+' focus='+document.activeElement.dataset.id);
await new Promise(r=>setTimeout(r,10));
pad('down');assert(document.activeElement.dataset.id==='name','Focus advances after callback');
pad('accept');assert(document.querySelector('[role=dialog]'),'Text editor must open from A');
pad('secondary');pad('back');assert(document.activeElement.value==='Trai','Cancel must preserve text');
pad('back');assert(sent.at(-1)[1].action==='back','Back must route exactly once');
`,'mod-menu');
check('mods/sixm/src/directory/index.html',`
const model={type:'sixm-directory',mode:'free',servers:[{id:'local',name:'City',mode:'free',tags:[],players:1,capacity:10,compatible:true}],setup:{name:'',target:''}};
post(model);pad('accept');
assert(document.querySelector('[role=dialog]'),'Welcome uses controller keyboard');
const key=()=>document.activeElement.textContent;
assert(key()==='1','Keyboard starts on the first key');
pad('left');pad('up');assert(key()==='1','Left/Up must not wrap to the opposite edge');
pad('right');assert(key()==='2','Right moves right');
pad('down');assert(key()==='W','Down moves down');
pad('left');assert(key()==='Q','Left moves left');
pad('up');assert(key()==='1','Up moves up');
pad('accept');pad('accept');pad('accept');
const done=[...document.querySelectorAll('[role=dialog] button')].find(el=>el.textContent==='Done');
done.click();assert(by('character').value==='111','Controller text did not reach the name field');
by('saveName').focus();pad('accept');assert(sent.at(-1)[0]==='/name','A must submit the valid name');
post({...model,setup:null});pad('tertiary');
assert(!by('guide').hidden,'Y must open guide');pad('back');assert(by('guide').hidden,'B must exit guide');
`,'welcome');

// What the game answers: the change, and the one that had the key swapped.
const bindings=`
const rows=[{id:'menu',label:'Server browser',group:'Shortcuts',key:118,pad:1,defaultKey:118,defaultPad:1},
{id:'chat',label:'Open chat',group:'Shortcuts',key:84,pad:0,defaultKey:84,defaultPad:0},
{id:'ride',label:'Enter passenger seat',group:'Shortcuts',key:72,pad:0,defaultKey:72,defaultPad:0},
{id:'talk',label:'Proximity chat (hold to talk)',group:'Shortcuts',key:78,pad:0,defaultKey:78,defaultPad:0}];
const keys=[[0,'Unbound'],[72,'H'],[78,'N'],[84,'T'],[89,'Y'],[118,'F7'],[119,'F8']];
post({type:'sixm-rebinds',controlsFirst:true,rows,keys,holdKeys:{talk:[...keys,[5,'Mouse 4'],[162,'Left Ctrl'],[165,'Right Alt']]},pads:[[0,'Unbound'],[1,'A'],[2,'B']],
voice:{current:{enabled:true,noiseSuppression:true,mic:100,output:100},defaults:{enabled:true,noiseSuppression:true,mic:100,output:100},levels:{mic:[50,150],output:[0,150]}}});
for(const [id,low] of [['voiceMic','50%'],['voiceOutput','0%']]){const o=[...by(id).options].map(x=>x.textContent);
assert(o[0]===low&&o.at(-1)==='150%'&&o.includes('100% (default)')&&by(id).value==='100',id+' runs to 150%, 100% by default: '+o.join(' '));}
let refuse=null;const now=rows.map(r=>({id:r.id,key:r.key,pad:r.pad}));
window._handle=async(route,init)=>{
  const data=JSON.parse(init.body);sent.push([route,data]);
  if(refuse)return {ok:true,json:async()=>({ok:false,error:refuse})};
  if(route==='/binding-set'){const r=now.find(x=>x.id===data.id),o=data.value&&now.find(x=>x!==r&&x[data.field]===data.value);if(o)o[data.field]=r[data.field];r[data.field]=data.value;}
  if(route==='/bindings-save')for(const x of data.rows)Object.assign(now.find(y=>y.id===x.id),x);
  return {ok:true,json:async()=>({ok:true,rows:now.map(r=>({...r})),note:'changed'})};
};
const soon=(n=10)=>new Promise(r=>setTimeout(r,n));
const press=(code,keyCode,key,more={})=>{const e=new KeyboardEvent('keydown',{code,key,keyCode,bubbles:true,cancelable:true,...more});(document.activeElement||document.body).dispatchEvent(e);return e;};
const down=(el,button)=>el.dispatchEvent(new MouseEvent('mousedown',{button,bubbles:true,cancelable:true}));
`;
check('mods/sixm/src/directory/index.html',bindings+`
assert(!by('rebinds').hidden,'Controls screen must be visible');
by('key-chat').click();
assert(by('key-chat').textContent==='Press a key…','A click waits for a key');
press('KeyY',89,'y');await soon();
assert(sent.length===1&&sent[0][0]==='/binding-set'&&sent[0][1].id==='chat'&&sent[0][1].field==='key'&&sent[0][1].value===89,'The pressed key is saved at once');
assert(by('key-chat').textContent==='Y'&&by('bindStatus').textContent==='changed','The page shows it');
assert(document.activeElement===by('key-chat'),'Focus stays on what was changed');
by('key-chat').click();press('KeyH',72,'h');await soon();
assert(by('key-chat').textContent==='H'&&by('key-ride').textContent==='Y','Both sides of a swap are shown');
const count=sent.length;
by('key-chat').click();press('Escape',27,'Escape');await soon();
assert(sent.length===count&&by('key-chat').textContent==='H'&&!by('rebinds').hidden,'Escape keeps the key and the page');
by('key-chat').click();press('Numpad5',101,'5');await soon();
assert(sent.length===count&&by('key-chat').textContent==='Press a key…'&&by('bindStatus').textContent.includes('can’t be used'),'A key that is none says so and waits on');
press('F8',119,'F8');await soon();assert(by('key-chat').textContent==='F8','F keys are heard');
by('key-chat').click();refuse='Use another.';press('KeyT',84,'t');await soon();refuse=null;
assert(by('key-chat').textContent==='F8'&&by('bindStatus').textContent==='Use another.','A refusal puts the old one back and says why');
by('key-chat').parentElement.querySelector('.bindClear').click();await soon();
assert(by('key-chat').textContent==='Unbound','× takes the key away');
by('bindReset').click();await soon();
assert(sent.at(-1)[0]==='/bindings-save'&&sent.at(-1)[1].rows.find(r=>r.id==='chat').key===84&&by('key-chat').textContent==='T','Reset saves the defaults');
press('Escape',27,'Escape');await soon();
assert(sent.filter(([route])=>route==='/close').length===1,'Escape closes the page once');
`,'rebinds');
check('mods/sixm/src/directory/index.html',bindings+`
const picker=by('pad-menu');
picker.focus();pad('accept');
assert(document.querySelector('[role=dialog]'),'A opens the button list');
pad('up');assert(document.activeElement.textContent==='Unbound'||document.activeElement.textContent==='A','The list stays in its ends');
pad('back');
assert(!document.querySelector('[role=dialog]')&&picker.value==='1'&&sent.length===0,'First B closes the list, not the page');
down(picker,0);
assert(document.querySelector('[role=dialog]'),'The mouse gets the list inside the page too');
[...document.querySelectorAll('[role=dialog] button')].find(b=>b.textContent==='B').click();await soon();
assert(sent.at(-1)[0]==='/binding-set'&&sent.at(-1)[1].field==='pad'&&sent.at(-1)[1].value===2&&by('pad-menu').value==='2','The button is saved at once');
by('key-menu').focus();pad('accept');
assert(by('key-menu').textContent==='Press a key…','A on a key waits for a key');
pad('down');assert(by('key-menu').textContent==='Press a key…','The controller does not move meanwhile');
pad('back');assert(by('key-menu').textContent==='F7','B stops waiting');
pad('down');assert(document.activeElement===by('key-chat'),'Down goes to the next key');
pad('back');await soon();
assert(sent.filter(([route])=>route==='/close').length===1,'B then closes the page once');
`,'rebinds-controller');
check('mods/sixm/src/directory/index.html',bindings+`
const hints=()=>[...new Set([...document.querySelectorAll('[data-talk-key]')].map(el=>el.textContent))].join();
by('voiceTab').click();
assert(hints()==='N','Hints start on the saved key');
by('voiceTab').focus();pad('down');assert(document.activeElement===by('talkChange'),'Down from the Voice tab reaches the talk key');
pad('accept');
assert(!by('controlsPanel').hidden&&by('key-talk').textContent==='Press a key…','Change waits for the talk key under Controls');
down(by('key-chat'),3);await soon();
assert(sent.at(-1)[0]==='/binding-set'&&sent.at(-1)[1].value===5,'A mouse side button is heard');
assert(hints()==='Mouse 4','Hints follow the key, got '+hints());
by('key-talk').click();press('ControlLeft',17,'Control');press('AltRight',18,'AltGraph');await soon(90);
assert(sent.at(-1)[1].value===165&&hints()==='Right Alt','Alt Gr is the right Alt, not Ctrl: '+hints());
by('key-talk').click();press('ControlLeft',17,'Control');await soon(90);
assert(hints()==='Left Ctrl','Ctrl alone is Ctrl');
by('key-chat').click();down(by('bindStatus'),3);await soon();
assert(by('key-chat').textContent==='T','Only talking takes the mouse');
`,'talk-key');
check('mods/sixm/src/directory/index.html',`
post({type:'sixm-directory',mode:'free',servers:[{id:'first',name:'City',mode:'free',tags:[],players:1,capacity:10,compatible:true},
{id:'second',name:'Suburbs',mode:'free',tags:[],players:0,capacity:10,compatible:true}]});
pad('accept');
assert(sent[0]?.[0]==='/join'&&sent[0][1].id==='first','First A from a fresh directory must join the selected server');
await new Promise(r=>setTimeout(r,10));
pad('back');
assert(sent.filter(([route])=>route==='/close').length===1,'B closes the directory once');
`,'directory-a-b');
check('mods/sixm/src/directory/index.html',`
const model={type:'sixm-directory',mode:'free',switches:{story:true,free:false},servers:[{id:'story',name:'Story',mode:'story',tags:[],players:1,capacity:10,compatible:true}]};
post(model);
pad('accept');
assert(sent.length===1&&sent[0][0]==='/join','A reviews a mode switch, never immediately applies it');
await new Promise(r=>setTimeout(r,10));
post({...model,confirm:'story'});
pad('accept');
assert(sent.length===2&&sent[1][0]==='/switch','Second A must explicitly confirm the already-reviewed switch');
`,'directory-switch-confirm');
check('mods/sixm/src/directory/index.html',`
const model={type:'sixm-directory',mode:'free',switches:{story:true,free:true},servers:[{id:'free',name:'Free',mode:'free',tags:[],players:1,capacity:10,compatible:true}]};
post(model);
pad('accept');
assert(sent.length===1&&sent[0][0]==='/join','A reviews a mode switch, never immediately applies it');
await new Promise(r=>setTimeout(r,10));
post({...model,confirm:'free'});
pad('accept');
assert(sent.length===2&&sent[1][0]==='/switch','Second A must explicitly confirm the already-reviewed switch');
`,'directory-switch-unknown-mode');
check('mods/sixm/src/directory/index.html',`
post({type:'sixm-directory',mode:'free',servers:[
  {id:'city',name:'City',mode:'free',tags:[],players:2,capacity:10,compatible:true},
  {id:'shore',name:'Shore',mode:'free',tags:[],players:1,capacity:10,compatible:true}
]});
pad('down');
assert(document.activeElement.dataset.server==='shore'&&by('serverName').textContent==='Shore','Down selection: '+JSON.stringify({focused:document.activeElement.dataset.server||document.activeElement.id||document.activeElement.tagName,selected:by('serverName').textContent,list:[...by('list').children].map(r=>r.dataset.server),mode:document.documentElement.dataset.sixmInput}));
pad('up');
assert(document.activeElement.dataset.server==='city'&&by('serverName').textContent==='City','Up moves back to the previous server and updates details');
pad('accept');assert(sent[0]?.[1]?.id==='city','The selected server and joined server must match');
`,'directory-directions');
check('apps/sixm-server/resources/chat/ui/index.html',`
post({type:'sixm-server-chat',open:true,lines:[],initial:'Keyboard test',history:[]});
const enter=(opts={})=>new KeyboardEvent('keydown',{bubbles:true,cancelable:true,key:'Enter',...opts});
by('line').dispatchEvent(enter({isComposing:true}));
by('line').dispatchEvent(enter({repeat:true}));
assert(sent.length===0,'Enter during composition or repeat must not send');
const key=enter({code:'NumpadEnter'});
by('line').dispatchEvent(key);
assert(key.defaultPrevented&&sent[0]?.[1]?.text==='Keyboard test','Enter must explicitly submit via chat route');
by('line').dispatchEvent(enter());
by('send').click();
assert(sent.length===1,'Click must not duplicate a pending Enter send');
post({type:'sixm-server-chat',open:false,lines:[],history:[]});
post({type:'sixm-server-chat',open:true,lines:[],initial:'Mouse test',history:[]});
by('send').click();
assert(sent.at(-1)?.[1]?.text==='Mouse test','Send button must call the chat action directly');
post({type:'sixm-server-chat',open:false,lines:[],history:[]});
post({type:'sixm-server-chat',open:true,lines:[],initial:'Hello',history:[]});
pad('accept');assert(document.querySelector('[role=dialog]'),'A must open chat keyboard');
pad('secondary');
[...document.querySelectorAll('[role=dialog] button')].find(el=>el.textContent==='Done').click();
assert(by('line').value==='Hell','X must delete while editing');
pad('secondary');assert(sent.at(-1)[1].text==='Hell'&&sent.at(-1)[1].action==='send','X must send draft outside keyboard');
`,'chat');
}finally{fs.rmSync(tmp,{recursive:true,force:true,maxRetries:4,retryDelay:200});}