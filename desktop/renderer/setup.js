const $ = (id) => document.getElementById(id);
$('backend').onchange = () => { $('bed').style.display = $('backend').value === 'bedrock' ? '' : 'none'; };
$('ok').onclick = () => window.setup.submit({
  backend: $('backend').value, region: $('region').value.trim(), profile: $('profile').value.trim(), approval: $('approval').value,
});
$('cancel').onclick = () => window.setup.cancel();
window.setup.onStatus((t) => { $('doc').textContent = t; });
