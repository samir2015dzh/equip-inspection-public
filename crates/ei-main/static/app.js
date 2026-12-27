// 后台页面脚本（工单 #67）：侧栏收起、手机抽屉与筛选条收起、宽表滚动与堆叠、设备勾选框的搜索与计数、异常单号回车即存。
// 脚本不可用时页面照常能用：导航、筛选、翻页、勾选、提交都是普通链接与表单。
(function () {
  'use strict';
  var root = document.documentElement;
  // 放在 <head> 里先执行这一句：收起过侧栏的，打开页面时不闪一下
  try { if (localStorage.getItem('rail') === '1') root.classList.add('rail'); } catch (e) { /* 浏览器不让存就算了 */ }

  function each(selector, run, scope) { Array.prototype.forEach.call((scope || document).querySelectorAll(selector), run); }

  function sidebar() {
    var fold = document.querySelector('.fold');
    if (fold) fold.addEventListener('click', function () {
      var on = root.classList.toggle('rail');
      fold.setAttribute('aria-expanded', String(!on));
      try { localStorage.setItem('rail', on ? '1' : '0'); } catch (e) { /* 同上 */ }
    });
    var nav = document.getElementById('nav');
    document.addEventListener('keydown', function (event) {
      if (event.key === 'Escape' && nav && nav.checked) { nav.checked = false; nav.focus(); }
    });
    // 当前页的入口滚到看得见的地方
    var current = document.querySelector('.side a.on'), box = document.querySelector('.side nav');
    if (current && box && current.offsetTop > box.clientHeight - 60) box.scrollTop = current.offsetTop - box.clientHeight / 2;
  }

  // 表单里「名称 + 输入框」绑在一起换行，不会名称留在上一行、框跑到下一行
  function pairs() {
    each('.wrap form input, .wrap form select', function (field) {
      var before = field.previousSibling;
      if (/^(hidden|checkbox|radio|file)$/.test(field.type) || field.closest('label') || !before || before.nodeType !== 3) return;
      var match = /(\S{1,14})\s*$/.exec(before.data);
      if (!match) return;
      var name = before.splitText(match.index), box = document.createElement('span');
      box.className = 'pair';
      name.parentNode.insertBefore(box, name);
      box.appendChild(name);
      box.appendChild(field);
    });
  }

  // 宽表：外面套一层可横向滚动的框；class="stack" 的清单在手机上一行变一张小卡片（列名取表头）
  function tables() {
    each('.wrap table', function (table) {
      if (!table.closest('.scroll')) {
        var box = document.createElement('div');
        box.className = 'scroll';
        table.parentNode.insertBefore(box, table);
        box.appendChild(table);
      }
      if (!table.classList.contains('stack') || !table.rows.length) return;
      var names = Array.prototype.map.call(table.rows[0].cells, function (cell) { return cell.textContent.trim(); });
      table.rows[0].classList.add('hd');
      Array.prototype.forEach.call(table.rows, function (row, index) {
        if (index) Array.prototype.forEach.call(row.cells, function (cell, i) { if (names[i] && cell.colSpan === 1) cell.dataset.l = names[i]; });
      });
      table.classList.add('on');
    });
  }

  // 手机上筛选条先收起，一打开就看到清单；已经设了条件的在按钮上写明
  function filters() {
    if (!window.matchMedia('(max-width:640px)').matches) return;
    // 设备方阵在手机上很长：没选事业部时先收起
    each('details.fold-sm', function (block) { block.open = block.dataset.keepOpen === '1'; });
    each('form.filt', function (form) {
      if (form.querySelectorAll('label').length < 3) return;
      var set = Array.prototype.filter.call(form.querySelectorAll('label input,label select'), function (field) {
        return field.type === 'checkbox' ? field.checked : field.value !== '' && field.value !== '0';
      }).length;
      var button = document.createElement('button');
      button.type = 'button';
      button.className = 'secondary fbtn';
      button.textContent = set ? '筛选（已设 ' + set + ' 项）' : '筛选';
      button.setAttribute('aria-expanded', 'false');
      form.hidden = true;
      form.parentNode.insertBefore(button, form);
      button.addEventListener('click', function () {
        form.hidden = !form.hidden;
        button.setAttribute('aria-expanded', String(!form.hidden));
      });
    });
  }

  // 勾选设备：搜编号/名称、按事业部全选、当场报已选几台
  function pickers() {
    each('.dp', function (picker) {
      var count = picker.querySelector('.dp-count'), search = picker.querySelector('.dp-q');
      function tally() {
        count.textContent = '已选 ' + picker.querySelectorAll('.ds input:checked').length + ' 台';
        each('details', function (group) {
          var n = group.querySelectorAll('.ds input:checked').length;
          group.querySelector('.dp-n').textContent = n ? '，已选 ' + n : '';
        }, picker);
      }
      picker.addEventListener('change', function (event) {
        if (event.target.classList.contains('dp-all')) {
          var on = event.target.checked;
          // 搜索时只勾看得见的
          each('.ds label', function (label) { if (!label.hidden) label.firstElementChild.checked = on; }, event.target.closest('details'));
        }
        tally();
      });
      if (search) {
        search.closest('label').hidden = false;
        search.addEventListener('keydown', function (event) { if (event.key === 'Enter') event.preventDefault(); });
        search.addEventListener('input', function () {
          var wanted = search.value.trim().toLowerCase();
          each('details', function (group) {
            var shown = 0;
            each('.ds label', function (label) {
              label.hidden = wanted !== '' && label.textContent.toLowerCase().indexOf(wanted) < 0;
              if (!label.hidden) shown++;
            }, group);
            group.hidden = !shown;
            group.open = wanted !== '' ? shown > 0 : group.dataset.open === '1';
          }, picker);
        });
      }
      tally();
    });
  }

  // ERP 单号行内补录（#12 第 11 条）：回车（或点「存」）后台保存，结果写在该行下面，不刷新、不丢筛选
  function erpForms() {
    each('form.erp-form', function (form) {
      var input = form.querySelector('input[name=erp_order]'), state = form.querySelector('.erp-state');
      function say(text, kind) { state.textContent = text; state.className = kind + ' erp-state'; }
      input.addEventListener('input', function () {
        var dirty = input.value.trim() !== input.dataset.saved;
        input.classList.toggle('dirty', dirty);
        say(dirty ? '未保存，回车即存' : '', 'muted');
      });
      form.addEventListener('submit', function (event) {
        if (!window.fetch || !window.FormData) return;
        event.preventDefault();
        say('保存中…', 'muted');
        fetch(form.action, {method: 'POST', body: new FormData(form), headers: {'X-Requested-With': 'fetch'}, credentials: 'same-origin'})
          .then(function (response) { return response.json().then(function (body) { return {status: response.status, body: body}; }); })
          .then(function (result) {
            if (result.status === 200 && result.body.ok) {
              input.value = input.dataset.saved = result.body.erp_order;
              input.classList.remove('dirty');
              say('✔ ' + result.body.message, 'green');
            } else {
              say((result.body && result.body.message) || ('没存上，请重试（' + result.status + '）'), 'red');
            }
          })
          .catch(function () { say('没存上（网络或登录已过期），请重试或刷新页面', 'red'); });
      });
    });
  }

  // 没办成时把刚才填的内容填回原表单（工单 #99）：服务端把提交的字段放在 #refill 里带回。
  // 找提交地址相同、隐藏字段也对得上的那张表单（同一地址有多行表单时认得出是哪一行）；
  // 隐藏字段、文件框不动，要求当场再输一遍的确认框（autocomplete=off）也不替人填。
  function refill() {
    var box = document.getElementById('refill');
    if (!box) return;
    var sent = JSON.parse(box.textContent), values = {}, taken = {};
    sent.fields.forEach(function (pair) { (values[pair[0]] = values[pair[0]] || []).push(pair[1]); });
    var form = Array.prototype.filter.call(document.forms, function (candidate) {
      if (candidate.method !== 'post' || new URL(candidate.getAttribute('action') || '', location.href).pathname !== sent.path) return false;
      return Array.prototype.every.call(candidate.querySelectorAll('input[type=hidden]'), function (field) {
        return field.name === 'csrf_token' || /^seen_/.test(field.name) || !values[field.name] || values[field.name].indexOf(field.value) >= 0;
      });
    })[0];
    if (!form) return;
    Array.prototype.forEach.call(form.elements, function (field) {
      if (!field.name || /^(hidden|password|file|submit|button|reset)$/.test(field.type) || field.autocomplete === 'off') return;
      var list = values[field.name] || [];
      if (field.type === 'checkbox' || field.type === 'radio') {
        field.checked = list.indexOf(field.value) >= 0;
      } else if (field.type === 'select-multiple') {
        Array.prototype.forEach.call(field.options, function (option) { option.selected = list.indexOf(option.value) >= 0; });
      } else {
        // 同名的几个框按先后对应
        var index = taken[field.name] || 0;
        taken[field.name] = index + 1;
        if (index >= list.length) return;
        if (field.type === 'select-one' && !Array.prototype.some.call(field.options, function (option) { return option.value === list[index]; })) return;
        field.value = list[index];
      }
      field.dispatchEvent(new Event('change', {bubbles: true}));
    });
    // 表单收在折叠块里的，展开给人看
    for (var fold = form.closest('details'); fold; fold = fold.parentElement && fold.parentElement.closest('details')) fold.open = true;
  }

  document.addEventListener('DOMContentLoaded', function () { sidebar(); filters(); pairs(); tables(); pickers(); erpForms(); refill(); });
}());
