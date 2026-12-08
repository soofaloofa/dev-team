const $ = (id) => document.getElementById(id);
$('ok').onclick = () => window.setup.submit({
  region: $('region').value.trim(), profile: $('profile').value.trim(), approval: $('approval').value,
});
$('cancel').onclick = () => window.setup.cancel();
window.setup.onStatus((t) => { $('doc').textContent = t; });
