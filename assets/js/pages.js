/* Kalends 前端 · pages.js —— 页面级交互：切表、表内搜索、滚动与缩放的收尾，
   以及 boot() 启动。加载方式与作用域约定见 core.js 头注。 */

$('#btn-settings').onclick = openSettings;
// 切表：视图容器由库决定，不再逐个写死
function switchTab(key) {
  state.tab = key;
  closePop();
  clearAllSel(); // 选区跟着看得见的那张表走，换表就散掉，免得批量删到看不见的表里
  $('#t-search').value = views[key]?.q || '';
  document.querySelectorAll('.tab[data-tab]').forEach(x => {
    const on = x.dataset.tab === key;
    x.classList.toggle('on', on);
    if (on) x.setAttribute('aria-current', 'true'); else x.removeAttribute('aria-current');
  });
  document.querySelectorAll('.tablewrap[data-tab]').forEach(w => { w.hidden = w.dataset.tab !== key; });
  applyWidths(key); // 隐藏页里量不到自然宽，可见了补排
  renderViewPills(key); // 共用的胶囊行切到当前表
}
function bindTabs() {
  document.querySelectorAll('.tab[data-tab]').forEach(b => {
    b.onclick = () => switchTab(b.dataset.tab);
  });
}
bindTabs();
document.querySelectorAll('[data-close]').forEach(b => b.onclick = () => b.closest('dialog').close());

let tSearchTimer;
$('#t-search').addEventListener('input', e => {
  clearTimeout(tSearchTimer);
  tSearchTimer = setTimeout(() => {
    if (!views[state.tab]) return; // 一个库都不剩时没有表可搜
    views[state.tab].q = e.target.value;
    saveViews();
    RENDER[state.tab]();
  }, 180);
});
// 浮层内部的滚动不算
window.addEventListener('scroll', e => {
  if (popEl && !popEl.contains(e.target)) followPop();
}, true);
// 窗口尺寸变化：无手动列宽的表要重新装进容器
let refitTimer;
window.addEventListener('resize', () => {
  clearTimeout(refitTimer);
  refitTimer = setTimeout(() => {
    applyWidths(state.tab);
    if (state.overview) renderTimeline(); // 横轴的位置与泳道按容器宽度排
  }, 150);
});

syncUpFold();
$('#t-search').value = views[state.tab]?.q || '';

async function boot() {
  // 各库的表头与 COLS 由 loadAll → syncColls → ensureCollDom 按字段注册表生成。
  await loadAll();
  // 横轴按标签量出来的宽度分泳道：字体晚到的话宽度会变，到了再排一遍
  document.fonts?.ready.then(() => state.overview && renderTimeline());
}

// 首屏没加载成功时页面是个空壳，toast 几秒就消失：原因写进页面常驻，直到下一次加载成功
boot().catch(e => {
  const note = $('#boot-note');
  note.textContent = `加载失败：${e.message}`;
  note.hidden = false;
  toast('加载失败：' + e.message, true);
});
