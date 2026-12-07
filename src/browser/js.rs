//! Page-side scripts. Each is an expression evaluated in the page with `A` bound to the JSON
//! argument; the leading `/*dt:<name>*/` tag names the script (tests key off it).
use serde_json::Value;

const COMMON: &str = r##"
const SECRET_RE=/(pass(word|wd|code)?|otp|one[ _-]?time|token|secret|cvv|cvc|card[ _-]?(number|code)|\bpin\b|ssn)/i;
function words(s){return String(s||'').replace(/([a-z0-9])([A-Z])/g,'$1 $2');}
function isSecret(el){
  if(!el||el.nodeType!==1)return false;
  const t=(el.getAttribute('type')||'').toLowerCase();
  if(t==='password')return true;
  const ac=(el.getAttribute('autocomplete')||'').toLowerCase();
  if(/current-password|new-password|one-time-code|cc-csc/.test(ac))return true;
  if(el.tagName==='INPUT'||el.tagName==='TEXTAREA'){
    return SECRET_RE.test(words(el.getAttribute('name'))+' '+words(el.id)+' '+ac);
  }
  return false;
}
function refEl(r){const n=parseInt(String(r).slice(1),10);const a=window.__dtRefs||[];return a[n];}
"##;

/// Wrap `body` (a function body returning a JSON-able value) as an evaluable expression.
pub fn script(name: &str, arg: &Value, body: &str) -> String {
    format!(
        "(()=>{{/*dt:{name}*/const A={};{COMMON}{body}}})()",
        serde_json::to_string(arg).unwrap_or_else(|_| "null".into())
    )
}

pub const SNAPSHOT: &str = r##"
const MAX=18000;const refs=[];window.__dtRefs=refs;const out=[];let size=0,omitted=0,stop=false;
function vis(el){
  if(el.hidden||el.getAttribute('aria-hidden')==='true')return false;
  const s=getComputedStyle(el);return !(s.display==='none'||s.visibility==='hidden');
}
function clean(s,n){return String(s||'').replace(/\s+/g,' ').trim().slice(0,n||120);}
function label(el){
  let l=el.getAttribute('aria-label');
  if(!l&&el.labels&&el.labels[0])l=el.labels[0].innerText;
  if(!l)l=el.getAttribute('alt')||el.getAttribute('title')||el.getAttribute('placeholder');
  if(!l&&/^(A|BUTTON|SUMMARY|OPTION|LABEL)$/.test(el.tagName))l=el.innerText;
  if(!l&&/^H[1-6]$/.test(el.tagName))l=el.innerText;
  return clean(l);
}
function roleOf(el){
  const r=el.getAttribute('role');if(r)return {role:r,leaf:true};
  const t=el.tagName;
  if(t==='A'&&el.hasAttribute('href'))return {role:'link',leaf:true};
  if(t==='BUTTON')return {role:'button',leaf:true};
  if(t==='SELECT')return {role:'combobox',leaf:true};
  if(t==='TEXTAREA')return {role:'textbox',leaf:true};
  if(t==='SUMMARY')return {role:'button',leaf:true};
  if(t==='INPUT'){
    const ty=(el.getAttribute('type')||'text').toLowerCase();
    if(ty==='hidden')return null;
    if(ty==='checkbox'||ty==='radio')return {role:ty,leaf:true};
    if(ty==='submit'||ty==='button'||ty==='reset'||ty==='image')return {role:'button',leaf:true};
    return {role:ty==='password'?'password':'textbox',leaf:true};
  }
  if(/^H[1-6]$/.test(t))return {role:'heading',leaf:true,level:t[1]};
  if(t==='IMG'&&el.getAttribute('alt'))return {role:'img',leaf:true};
  const m={NAV:'navigation',MAIN:'main',HEADER:'banner',FOOTER:'contentinfo',ASIDE:'complementary',FORM:'form',DIALOG:'dialog',UL:'list',OL:'list',LI:'listitem',TABLE:'table',TR:'row',SECTION:null};
  if(m[t])return {role:m[t],leaf:false};
  return null;
}
function emit(line){
  if(size+line.length>MAX){omitted++;stop=true;return;}
  out.push(line);size+=line.length+1;
}
function walk(node,depth){
  if(stop)return;
  for(const c of node.childNodes){
    if(stop)return;
    if(c.nodeType===3){const t=clean(c.textContent,200);if(t)emit('  '.repeat(depth)+'- text "'+t+'"');continue;}
    if(c.nodeType!==1)continue;
    const tag=c.tagName;
    if(/^(SCRIPT|STYLE|NOSCRIPT|TEMPLATE|SVG|HEAD)$/i.test(tag))continue;
    if(!vis(c))continue;
    const r=roleOf(c);
    if(r){
      const id='e'+refs.length;refs.push(c);
      let line='  '.repeat(depth)+'- '+r.role+(r.level?' '+r.level:'');
      const nm=label(c);if(nm)line+=' "'+nm+'"';
      line+=' [ref='+id+']';
      if(c.tagName==='INPUT'||c.tagName==='TEXTAREA'||c.tagName==='SELECT'){
        const ty=(c.getAttribute('type')||'').toLowerCase();
        if(ty==='checkbox'||ty==='radio'){if(c.checked)line+=' [checked]';}
        else if(isSecret(c)){line+=' [secret field]';}
        else if(c.value&&ty!=='submit'&&ty!=='button'){line+=' value="'+clean(c.value,80)+'"';}
      }
      if(c.disabled)line+=' [disabled]';
      if(c.tagName==='A'&&c.href)line+=' href="'+clean(c.href,160)+'"';
      emit(line);
      if(!r.leaf)walk(c,depth+1);
    }else{
      if(c.shadowRoot)walk(c.shadowRoot,depth);
      if(tag==='IFRAME'||tag==='FRAME'){try{if(c.contentDocument&&c.contentDocument.body)walk(c.contentDocument.body,depth);}catch(e){}}
      walk(c,depth);
    }
  }
}
walk(document.body||document.documentElement,0);
return {url:location.href,title:document.title,outline:out.join('\n'),refs:refs.length,omitted:omitted};
"##;

pub const READ: &str = r##"
const t=document.body?document.body.innerText:'';
return {url:location.href,title:document.title,text:t.slice(0,A.max||20000),total:t.length};
"##;

pub const INFO: &str = r##"return {url:location.href,title:document.title};"##;

pub const REF_BOX: &str = r##"
const el=refEl(A.ref);
if(!el||!el.isConnected)return {error:'stale_ref'};
el.scrollIntoView({block:'center',inline:'center'});
const r=el.getBoundingClientRect();
if(r.width===0&&r.height===0)return {error:'not_visible'};
let x=r.left+r.width/2,y=r.top+r.height/2;
try{
  let w=el.ownerDocument.defaultView;
  // Input.dispatchMouseEvent wants top-level viewport coordinates: add each frame's offset.
  for(let i=0;i<16&&w&&w!==w.top;i++){
    const fe=w.frameElement;if(!fe)break;
    const f=fe.getBoundingClientRect();
    x+=f.left+fe.clientLeft;y+=f.top+fe.clientTop;
    w=w.parent;
  }
}catch(e){}
return {x:x,y:y,tag:el.tagName.toLowerCase(),secret:isSecret(el)};
"##;

pub const FOCUS: &str = r##"
const el=refEl(A.ref);
if(!el||!el.isConnected)return {error:'stale_ref'};
if(isSecret(el))return {error:'password_field'};
el.scrollIntoView({block:'center',inline:'center'});
el.focus();
if(A.clear){
  if(typeof el.select==='function')el.select();
  else if(el.isContentEditable){const r=document.createRange();r.selectNodeContents(el);const s=getSelection();s.removeAllRanges();s.addRange(r);}
}
const a=document.activeElement;
if(a!==el&&!el.contains(a))return {error:'not_focusable'};
return {ok:true,tag:el.tagName.toLowerCase()};
"##;

pub const ACTIVE: &str = r##"
let a=document.activeElement;
try{while(a&&a.shadowRoot&&a.shadowRoot.activeElement)a=a.shadowRoot.activeElement;}catch(e){}
if(a&&a.tagName==='IFRAME')return {secret:false,frame:true,tag:'iframe'};
return {secret:a?isSecret(a):false,tag:a?a.tagName.toLowerCase():'',editable:!!a&&(a.isContentEditable||/^(INPUT|TEXTAREA)$/.test(a.tagName))};
"##;

pub const SECRET_CHECK: &str = r##"
const pw=document.querySelectorAll('input[type=password]').length;
let filled=0;
for(const i of document.querySelectorAll('input,textarea')){if(isSecret(i)&&i.value&&(i.getAttribute('type')||'').toLowerCase()!=='password')filled++;}
let unreadable=0;
for(const f of document.querySelectorAll('iframe,frame')){try{if(!f.contentDocument)unreadable++;}catch(e){unreadable++;}}
unreadable+=document.querySelectorAll('object,embed').length;
return {passwordBoxes:pw,secretValues:filled,unreadableFrames:unreadable};
"##;

pub const HAS_TEXT: &str = r##"
const t=document.body?document.body.innerText:'';
return t.indexOf(A.text)>=0;
"##;

pub const SCROLL: &str =
    r##"window.scrollBy(A.dx||0,A.dy||0);return {x:window.scrollX,y:window.scrollY};"##;

/// `select_option`: choose options of a <select> by value or visible text, then fire input/change.
pub const SELECT: &str = r##"
const el=refEl(A.ref);
if(!el||!el.isConnected)return {error:'stale_ref'};
if(el.tagName!=='SELECT')return {error:'not_a_select'};
const want=(A.values||[]).map(String);
const opts=Array.from(el.options);
const pick=[];
for(const w of want){
  const o=opts.find(o=>o.value===w)||opts.find(o=>o.text.trim()===w);
  if(!o)return {error:'no_such_option',option:w};
  if(o.disabled)return {error:'option_disabled',option:w};
  pick.push(o);
}
if(!el.multiple&&pick.length>1)return {error:'not_multiple'};
for(const o of opts)o.selected=pick.includes(o);
el.dispatchEvent(new Event('input',{bubbles:true}));
el.dispatchEvent(new Event('change',{bubbles:true}));
return {selected:pick.map(o=>o.text.trim().slice(0,80))};
"##;

/// A file field the ref names: what it accepts.
pub const FILE_CHECK: &str = r##"
const el=refEl(A.ref);
if(!el||!el.isConnected)return {error:'stale_ref'};
if(el.tagName!=='INPUT'||(el.getAttribute('type')||'').toLowerCase()!=='file')return {error:'not_file_input'};
if(el.disabled)return {error:'disabled'};
return {multiple:el.multiple,directory:el.hasAttribute('webkitdirectory')};
"##;

/// The file field itself (evaluated without `returnByValue` to get an object id).
pub const FILE_NODE: &str = r##"return refEl(A.ref);"##;

/// Fire `input` and `change` on the focused field once the keys were typed.
pub const FILL_FINISH: &str = r##"
const a=document.activeElement;
if(!a)return false;
a.dispatchEvent(new Event('input',{bubbles:true}));
a.dispatchEvent(new Event('change',{bubbles:true}));
return true;
"##;

/// Box of a ref in page coordinates (for element screenshots).
pub const REF_RECT: &str = r##"
const el=refEl(A.ref);
if(!el||!el.isConnected)return {error:'stale_ref'};
el.scrollIntoView({block:'center',inline:'center'});
const r=el.getBoundingClientRect();
if(r.width===0&&r.height===0)return {error:'not_visible'};
return {x:r.left+window.scrollX,y:r.top+window.scrollY,w:r.width,h:r.height};
"##;

pub const ELEMENT_WAIT: &str = r##"
const el=document.querySelector(A.selector);
if(!el)return false;
if(A.visible){const r=el.getBoundingClientRect();const s=getComputedStyle(el);return r.width>0&&r.height>0&&s.visibility!=='hidden'&&s.display!=='none';}
return true;
"##;

pub const LOAD_STATE: &str = r##"
return {ready:document.readyState,n:performance.getEntriesByType('resource').length};
"##;

/// A cheap census of the page's own document for `browser.report_changes`: controls named by
/// role and label (never values), open dialogs, alert/status text and fields failing validation
/// (named by label only: a validation message can repeat what was typed).
pub const GLANCE: &str = r##"
const CAP=700,LIST=10;
function vis(el){
  if(el.hidden||el.getAttribute('aria-hidden')==='true')return false;
  const s=getComputedStyle(el);if(s.display==='none'||s.visibility==='hidden')return false;
  const r=el.getBoundingClientRect();return r.width>0||r.height>0;
}
function clean(s,n){return String(s||'').replace(/\s+/g,' ').trim().slice(0,n||80);}
function nameOf(el){
  let l=el.getAttribute('aria-label');
  if(!l&&el.labels&&el.labels[0])l=el.labels[0].innerText;
  if(!l)l=el.getAttribute('alt')||el.getAttribute('title')||el.getAttribute('placeholder');
  if(!l&&/^(A|BUTTON|SUMMARY|OPTION|LABEL|H[1-6])$/.test(el.tagName))l=el.innerText;
  if(!l&&el.tagName==='INPUT'&&/^(submit|button|reset)$/i.test(el.type||''))l=el.value;
  return clean(l,60);
}
function role(el){
  const r=el.getAttribute('role');if(r)return r;
  const t=el.tagName;
  if(t==='A')return 'link';if(t==='BUTTON')return 'button';if(t==='SELECT')return 'combobox';
  if(t==='TEXTAREA')return 'textbox';
  if(t==='INPUT'){const ty=(el.getAttribute('type')||'text').toLowerCase();
    if(ty==='checkbox'||ty==='radio')return ty;if(/^(submit|button|reset|image)$/.test(ty))return 'button';return 'textbox';}
  return 'generic';
}
const controls=[];let truncated=false;
for(const el of document.querySelectorAll('a[href],button,input:not([type=hidden]),select,textarea,[role=button],[role=link],[role=checkbox],[role=textbox],[role=tab],[role=menuitem]')){
  if(!vis(el))continue;
  if(controls.length>=CAP){truncated=true;break;}
  controls.push(role(el)+'|'+nameOf(el));
}
const dialogs=[];const capped={};
for(const el of document.querySelectorAll('dialog[open],[role=dialog],[role=alertdialog]')){
  if(!vis(el))continue;
  if(dialogs.length>=LIST){capped.dialogs=true;break;}
  dialogs.push(clean(el.getAttribute('aria-label')||(el.querySelector('h1,h2,h3')||{}).innerText||el.innerText,60));
}
const alerts=[];
for(const el of document.querySelectorAll('[role=alert],[role=status],[aria-live=assertive],[aria-live=polite]')){
  if(!vis(el))continue;const t=clean(el.innerText,160);if(!t)continue;
  if(alerts.length>=LIST){capped.alerts=true;break;}
  alerts.push(t);
}
const invalid=[];
for(const el of document.querySelectorAll('input:invalid,select:invalid,textarea:invalid')){
  if(!vis(el)||el.disabled)continue;
  if(invalid.length>=LIST){capped.invalid=true;break;}
  invalid.push(nameOf(el)||(el.name?clean(el.name,60):''));
}
return {url:location.href,title:document.title,controls:controls,dialogs:dialogs,alerts:alerts,invalid:invalid,truncated:truncated,capped:capped};
"##;

#[cfg(test)]
mod tests {
    use super::*;

    /// Every script must at least parse as JavaScript when node is available.
    #[test]
    fn scripts_are_syntactically_valid() {
        let Ok(node) = std::process::Command::new("node").arg("--version").output() else {
            return;
        };
        if !node.status.success() {
            return;
        }
        let arg = serde_json::json!({"ref":"e1","text":"x"});
        for (n, b) in [
            ("snapshot", SNAPSHOT),
            ("read", READ),
            ("info", INFO),
            ("refbox", REF_BOX),
            ("focus", FOCUS),
            ("active", ACTIVE),
            ("secret", SECRET_CHECK),
            ("hastext", HAS_TEXT),
            ("scroll", SCROLL),
            ("select", SELECT),
            ("filecheck", FILE_CHECK),
            ("filenode", FILE_NODE),
            ("fillfinish", FILL_FINISH),
            ("refrect", REF_RECT),
            ("elementwait", ELEMENT_WAIT),
            ("loadstate", LOAD_STATE),
            ("glance", GLANCE),
        ] {
            let src = script(n, &arg, b);
            let d = tempfile::tempdir().unwrap();
            let f = d.path().join("s.js");
            std::fs::write(
                &f,
                format!("new Function({});", serde_json::to_string(&src).unwrap()),
            )
            .unwrap();
            let st = std::process::Command::new("node").arg(&f).output().unwrap();
            assert!(
                st.status.success(),
                "{n}: {}",
                String::from_utf8_lossy(&st.stderr)
            );
        }
    }

    #[test]
    fn script_carries_tag_and_arg() {
        let s = script("snapshot", &serde_json::json!({"a": 1}), "return 1;");
        assert!(s.contains("/*dt:snapshot*/") && s.contains("const A={\"a\":1};"));
    }
}
