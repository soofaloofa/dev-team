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
