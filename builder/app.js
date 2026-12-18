const BACKEND = window.location.origin;
const LPPO_BIN = '/home/alex/.LPPO/bin/lppo';

let workspace = null;
let sourceTimer = null;
let runningProc = null;

/* ---------------------------------------------------------------- blocks */
const TOOLBOX_XML = `
<xml id="toolbox">
  <category name="Output" colour="#22c55e">
    <block type="lppo_output"></block>
  </category>
  <category name="Input" colour="#22c55e">
    <block type="lppo_input"></block>
  </category>
  <category name="Variables" colour="#a855f7" custom="VARIABLE"></category>
  <category name="Control" colour="#fb923c">
    <block type="lppo_if"></block>
    <block type="lppo_while"></block>
    <block type="lppo_for"></block>
    <block type="lppo_loop"></block>
    <block type="lppo_break"></block>
    <block type="lppo_continue"></block>
  </category>
  <category name="Logic" colour="#fbbf24">
    <block type="lppo_compare"></block>
    <block type="lppo_logic"></block>
    <block type="lppo_boolean"></block>
    <block type="lppo_not"></block>
  </category>
  <category name="Math" colour="#3b82f6">
    <block type="lppo_math"></block>
    <block type="lppo_number"></block>
    <block type="lppo_negate"></block>
  </category>
  <category name="Text" colour="#eab308">
    <block type="lppo_string"></block>
  </category>
  <category name="Functions" colour="#818cf8">
    <block type="lppo_proc_def"></block>
    <block type="lppo_proc_call"></block>
    <block type="lppo_return"></block>
  </category>
  <category name="Arrays" colour="#14b8a6">
    <block type="lppo_array"></block>
    <block type="lppo_array_get"></block>
  </category>
  <category name="Memory" colour="#64748b">
    <block type="lppo_alloc"></block>
    <block type="lppo_dealloc"></block>
  </category>
</xml>
`;

const BLOCKS_JSON = [
  {
    "type": "lppo_var_declare",
    "message0": "let %1 %2: %3 = %4",
    "args0": [
      {"type": "field_input", "name": "VAR_NAME", "text": "x"},
      {"type": "field_checkbox", "name": "MUT", "checked": false},
      {"type": "field_dropdown", "name": "VAR_TYPE", "options": [["Int64","Int64"],["Bool","Bool"],["Str","Str"],["Void","Void"],["Arr<Int64>","Arr<Int64>"],["Arr<Str>","Arr<Str>"],["Arr<Bool>","Arr<Bool>"],["Option<T>","Option<T>"],["Result<T,E>","Result<T,E>"]]},
      {"type": "input_value", "name": "VALUE"}
    ],
    "previousStatement": null,
    "nextStatement": null,
    "colour": "#a855f7",
    "tooltip": "Declare a variable",
    "helpUrl": ""
  },
  {
    "type": "lppo_var_set",
    "message0": "set %1 to %2",
    "args0": [
      {"type": "field_input", "name": "VAR_NAME", "text": "x"},
      {"type": "input_value", "name": "VALUE"}
    ],
    "previousStatement": null,
    "nextStatement": null,
    "colour": "#a855f7",
    "tooltip": "Assign to a variable"
  },
  {
    "type": "lppo_var_get",
    "message0": "%1",
    "args0": [{"type": "field_input", "name": "VAR_NAME", "text": "x"}],
    "output": null,
    "colour": "#a855f7",
    "tooltip": "Variable value"
  },
  {
    "type": "lppo_output",
    "message0": "out %1",
    "args0": [{"type": "input_value", "name": "VALUE"}],
    "previousStatement": null,
    "nextStatement": null,
    "colour": "#22c55e",
    "tooltip": "Print a value"
  },
  {
    "type": "lppo_input",
    "message0": "input %1: %2 with %3",
    "args0": [
      {"type": "field_input", "name": "VAR_NAME", "text": "name"},
      {"type": "field_dropdown", "name": "VAR_TYPE", "options": [["Str","Str"],["Int64","Int64"],["Bool","Bool"]]},
      {"type": "input_value", "name": "PROMPT"}
    ],
    "previousStatement": null,
    "nextStatement": null,
    "colour": "#22c55e",
    "tooltip": "Read user input"
  },
  {
    "type": "lppo_number",
    "message0": "%1",
    "args0": [{"type": "field_input", "name": "NUM", "text": "0"}],
    "output": "Number",
    "colour": "#3b82f6",
    "tooltip": "A number"
  },
  {
    "type": "lppo_string",
    "message0": "%1",
    "args0": [{"type": "field_input", "name": "TEXT", "text": "\""}],
    "output": "String",
    "colour": "#eab308",
    "tooltip": "A string"
  },
  {
    "type": "lppo_boolean",
    "message0": "%1",
    "args0": [{"type": "field_dropdown", "name": "BOOL", "options": [["true","true"],["false","false"]]}],
    "output": "Boolean",
    "colour": "#fbbf24",
    "tooltip": "A boolean"
  },
  {
    "type": "lppo_math",
    "message0": "%1 %2 %3",
    "args0": [
      {"type": "input_value", "name": "A"},
      {"type": "field_dropdown", "name": "OP", "options": [["+","+"],["-","-"],["*","*"],["/","/"],["%","%"]]},
      {"type": "input_value", "name": "B"}
    ],
    "output": "Number",
    "colour": "#3b82f6",
    "tooltip": "Math operation"
  },
  {
    "type": "lppo_negate",
    "message0": "-%1",
    "args0": [{"type": "input_value", "name": "A"}],
    "output": "Number",
    "colour": "#3b82f6",
    "tooltip": "Negate"
  },
  {
    "type": "lppo_compare",
    "message0": "%1 %2 %3",
    "args0": [
      {"type": "input_value", "name": "A"},
      {"type": "field_dropdown", "name": "OP", "options": [["==","=="],["!=","!="],["<","<"],[">",">"],["<=","<="],[">=",">="]]},
      {"type": "input_value", "name": "B"}
    ],
    "output": "Boolean",
    "colour": "#fbbf24",
    "tooltip": "Comparison"
  },
  {
    "type": "lppo_logic",
    "message0": "%1 %2 %3",
    "args0": [
      {"type": "input_value", "name": "A"},
      {"type": "field_dropdown", "name": "OP", "options": [["and","and"],["or","or"]]},
      {"type": "input_value", "name": "B"}
    ],
    "output": "Boolean",
    "colour": "#fbbf24",
    "tooltip": "Logical operation"
  },
  {
    "type": "lppo_not",
    "message0": "not %1",
    "args0": [{"type": "input_value", "name": "A"}],
    "output": "Boolean",
    "colour": "#fbbf24",
    "tooltip": "Logical not"
  },
  {
    "type": "lppo_if",
    "message0": "if %1",
    "args0": [{"type": "input_value", "name": "COND"}],
    "message1": "%1",
    "args1": [{"type": "input_statement", "name": "DO"}],
    "inputsInline": false,
    "previousStatement": null,
    "nextStatement": null,
    "colour": "#fb923c",
    "tooltip": "If / else"
  },
  {
    "type": "lppo_while",
    "message0": "while %1",
    "args0": [{"type": "input_value", "name": "COND"}],
    "message1": "%1",
    "args1": [{"type": "input_statement", "name": "DO"}],
    "inputsInline": false,
    "previousStatement": null,
    "nextStatement": null,
    "colour": "#fb923c",
    "tooltip": "While loop"
  },
  {
    "type": "lppo_for",
    "message0": "for %1: %2 in %3",
    "args0": [
      {"type": "field_input", "name": "VAR_NAME", "text": "n"},
      {"type": "field_dropdown", "name": "VAR_TYPE", "options": [["Int64","Int64"],["Str","Str"],["Bool","Bool"]]},
      {"type": "input_value", "name": "LIST"}
    ],
    "message1": "%1",
    "args1": [{"type": "input_statement", "name": "DO"}],
    "inputsInline": false,
    "previousStatement": null,
    "nextStatement": null,
    "colour": "#fb923c",
    "tooltip": "For loop"
  },
  {
    "type": "lppo_loop",
    "message0": "loop",
    "args0": [{"type": "input_statement", "name": "DO"}],
    "previousStatement": null,
    "nextStatement": null,
    "colour": "#fb923c",
    "tooltip": "Infinite loop"
  },
  {
    "type": "lppo_break",
    "message0": "break",
    "previousStatement": null,
    "nextStatement": null,
    "colour": "#fb923c",
    "tooltip": "Break loop"
  },
  {
    "type": "lppo_continue",
    "message0": "continue",
    "previousStatement": null,
    "nextStatement": null,
    "colour": "#fb923c",
    "tooltip": "Continue loop"
  },
  {
    "type": "lppo_proc_def",
    "message0": "pub proc %1(%2) -> %3",
    "args0": [
      {"type": "field_input", "name": "NAME", "text": "main"},
      {"type": "field_input", "name": "ARGS", "text": ""},
      {"type": "field_dropdown", "name": "RET_TYPE", "options": [["Void","Void"],["Int64","Int64"],["Bool","Bool"],["Str","Str"]]}
    ],
    "message1": "%1",
    "args1": [{"type": "input_statement", "name": "DO"}],
    "inputsInline": false,
    "colour": "#818cf8",
    "tooltip": "Procedure definition",
    "deletable": false
  },
  {
    "type": "lppo_proc_call",
    "message0": "call %1",
    "args0": [{"type": "field_input", "name": "NAME", "text": "main"}],
    "previousStatement": null,
    "nextStatement": null,
    "colour": "#818cf8",
    "tooltip": "Call a procedure"
  },
  {
    "type": "lppo_return",
    "message0": "return %1",
    "args0": [{"type": "input_value", "name": "VALUE"}],
    "previousStatement": null,
    "nextStatement": null,
    "colour": "#818cf8",
    "tooltip": "Return from procedure"
  },
  {
    "type": "lppo_array",
    "message0": "[%1]",
    "args0": [{"type": "input_value", "name": "LIST"}],
    "output": "Array",
    "colour": "#14b8a6",
    "tooltip": "Array literal"
  },
  {
    "type": "lppo_array_get",
    "message0": "%1[%2]",
    "args0": [
      {"type": "input_value", "name": "LIST"},
      {"type": "input_value", "name": "INDEX"}
    ],
    "output": "Array",
    "colour": "#14b8a6",
    "tooltip": "Array element"
  },
  {
    "type": "lppo_alloc",
    "message0": "alloc %1: %2",
    "args0": [
      {"type": "field_input", "name": "VAR_NAME", "text": "p"},
      {"type": "field_dropdown", "name": "TYPE", "options": [["Int64","Int64"],["Str","Str"],["Bool","Bool"]]}
    ],
    "previousStatement": null,
    "nextStatement": null,
    "colour": "#64748b",
    "tooltip": "Allocate memory"
  },
  {
    "type": "lppo_dealloc",
    "message0": "dealloc %1",
    "args0": [{"type": "field_input", "name": "VAR_NAME", "text": "p"}],
    "previousStatement": null,
    "nextStatement": null,
    "colour": "#64748b",
    "tooltip": "Deallocate memory"
  }
];

const TYPE_ORDERS = { ATOMIC: 0, ASSIGNMENT: 1, UNARY: 2, MULTIPLICATIVE: 3, ADDITIVE: 4, RELATIONAL: 5, LOGICAL_AND: 6, LOGICAL_OR: 7, NONE: 99 };

/* ---------------------------------------------------------------- init */
function init() {
  Blockly.defineBlocksWithJsonArray(BLOCKS_JSON);

  workspace = Blockly.inject('blockly-root', {
    toolbox: TOOLBOX_XML,
    scrollbars: true,
    colours: { workspace: '#0f172a' },
    trashcan: true,
    comments: false,
    disable: false,
    move: { scrollbars: true },
    zoom: { controls: true, wheel: true, startScale: 1.0, maxScale: 3, minScale: 0.3, scaleSpeed: 1.2 }
  });

  /* Build default "Hello, LPPO!" program programmatically */
  const main = workspace.newBlock('lppo_proc_def');
  main.initSvg();
  main.render();
  main.setFieldValue('main', 'NAME');
  main.setFieldValue('', 'ARGS');
  main.setFieldValue('Void', 'RET_TYPE');
  main.moveBy(40, 40);

  const outBlock = workspace.newBlock('lppo_output');
  outBlock.initSvg();
  outBlock.render();
  const doInput = main.getInput('DO');
  outBlock.previousConnection.connect(doInput.connection);

  const strBlock = workspace.newBlock('lppo_string');
  strBlock.initSvg();
  strBlock.render();
  strBlock.setFieldValue('"Hello, LPPO!"', 'TEXT');
  const valInput = outBlock.getInput('VALUE');
  strBlock.outputConnection.connect(valInput.connection);

  workspace.addChangeListener(() => { scheduleSourceUpdate(); });
  scheduleSourceUpdate();

  /* UI wiring */
  document.getElementById('btn-run').addEventListener('click', runCode);
  document.getElementById('btn-stop').addEventListener('click', stopCode);
  document.getElementById('btn-clear').addEventListener('click', () => { workspace.clear(); toast('Workspace cleared'); });
  document.getElementById('btn-copy-src').addEventListener('click', copySource);
  document.getElementById('btn-download').addEventListener('click', downloadSource);
  document.getElementById('example-select').addEventListener('change', (e) => { if (e.value) loadExample(e.value); e.target.value = ''; });
}

function scheduleSourceUpdate() {
  if (sourceTimer) clearTimeout(sourceTimer);
  sourceTimer = setTimeout(updateSource, 300);
}

/* ---------------------------------------------------------------- codegen */
function quoteStr(s) {
  return '"' + String(s).replace(/\\/g, '\\\\').replace(/"/g, '\\"').replace(/\n/g, '\\n') + '"';
}

function getField(block, name) {
  const f = block.getField(name);
  return f ? f.getText() : '';
}

function genValue(block, inputName, order) {
  const child = block.inputList ? null : null;
  const input = block.inputList ? block.inputList.find(i => i.name === inputName) : null;
  let target = null;
  if (input && input.connection) target = input.connection.targetBlock();
  if (!target) {
    switch (inputName) {
      case 'VALUE': case 'COND': case 'LIST': case 'A': case 'B': case 'INDEX': case 'PROMPT': return '0';
      default: return '0';
    }
  }
  return genBlock(target);
}

function genStmtInput(block, inputName, indentLevel) {
  const input = block.inputList ? block.inputList.find(i => i.name === inputName) : null;
  if (!input || !input.connection) return '';
  const target = input.connection.targetBlock();
  if (!target) return '';
  let code = genBlockChain(target);
  if (code) code = indent(code, indentLevel);
  return code;
}

function indent(text, n) {
  const pad = '    '.repeat(n);
  return text.split('\n').map(l => (l.trim() ? pad + l : l)).join('\n');
}

function genBlockChain(block) {
  let code = genBlock(block);
  const next = block.nextConnection && block.nextConnection.targetBlock();
  if (next) {
    code += genBlockChain(next);
  }
  return code;
}

function genBlock(block) {
  const t = block.type;
  switch (t) {
    case 'lppo_var_declare': {
      const mut = getField(block, 'MUT') === 'true' ? 'mut ' : '';
      const name = getField(block, 'VAR_NAME') || 'x';
      const type = getField(block, 'VAR_TYPE') || 'Int64';
      const val = genValue(block, 'VALUE');
      return `let own ${mut}${name}: ${type} = ${val};\n`;
    }
    case 'lppo_var_set':
      return `set ${getField(block, 'VAR_NAME') || 'x'} = ${genValue(block, 'VALUE')};\n`;
    case 'lppo_var_get':
      return getField(block, 'VAR_NAME') || 'x';
    case 'lppo_output':
      return `out ${genValue(block, 'VALUE')};\n`;
    case 'lppo_input': {
      const name = getField(block, 'VAR_NAME') || 'name';
      const type = getField(block, 'VAR_TYPE') || 'Str';
      const prompt = genValue(block, 'PROMPT');
      return `input ${name}: ${type} with ${prompt};\n`;
    }
    case 'lppo_number':
      return (getField(block, 'NUM') || '0').replace(/"/g, '');
    case 'lppo_string':
      return quoteStr((getField(block, 'TEXT') || '').replace(/^"/, '').replace(/"$/, ''));
    case 'lppo_boolean':
      return getField(block, 'BOOL') || 'false';
    case 'lppo_math': {
      const a = genValue(block, 'A');
      const b = genValue(block, 'B');
      const op = getField(block, 'OP') || '+';
      return `(${a} ${op} ${b})`;
    }
    case 'lppo_negate':
      return `(-${genValue(block, 'A')})`;
    case 'lppo_compare': {
      const a = genValue(block, 'A');
      const b = genValue(block, 'B');
      const op = getField(block, 'OP') || '==';
      return `(${a} ${op} ${b})`;
    }
    case 'lppo_logic': {
      const a = genValue(block, 'A');
      const b = genValue(block, 'B');
      const op = getField(block, 'OP') || 'and';
      return `(${a} ${op} ${b})`;
    }
    case 'lppo_not':
      return `(not ${genValue(block, 'A')})`;
    case 'lppo_if': {
      const cond = genValue(block, 'COND');
      const dob = block.inputList.find(i => i.name === 'DO');
      let doCode = '';
      if (dob && dob.connection) {
        const tgt = dob.connection.targetBlock();
        if (tgt) doCode = genBlockChain(tgt);
      }
      return `if ${cond} {\n${indent(doCode, 1)}}\n`;
    }
    case 'lppo_while': {
      const cond = genValue(block, 'COND');
      const dob = block.inputList.find(i => i.name === 'DO');
      let doCode = '';
      if (dob && dob.connection) {
        const tgt = dob.connection.targetBlock();
        if (tgt) doCode = genBlockChain(tgt);
      }
      return `while ${cond} {\n${indent(doCode, 1)}}\n`;
    }
    case 'lppo_for': {
      const name = getField(block, 'VAR_NAME') || 'n';
      const type = getField(block, 'VAR_TYPE') || 'Int64';
      const list = genValue(block, 'LIST');
      const dob = block.inputList.find(i => i.name === 'DO');
      let doCode = '';
      if (dob && dob.connection) {
        const tgt = dob.connection.targetBlock();
        if (tgt) doCode = genBlockChain(tgt);
      }
      return `for ${name}: ${type} in ${list} {\n${indent(doCode, 1)}}\n`;
    }
    case 'lppo_loop': {
      const dob = block.inputList.find(i => i.name === 'DO');
      let doCode = '';
      if (dob && dob.connection) {
        const tgt = dob.connection.targetBlock();
        if (tgt) doCode = genBlockChain(tgt);
      }
      return `loop {\n${indent(doCode, 1)}}\n`;
    }
    case 'lppo_break': return 'break;\n';
    case 'lppo_continue': return 'continue;\n';
    case 'lppo_proc_def': {
      const name = getField(block, 'NAME') || 'main';
      const args = getField(block, 'ARGS') || '';
      const ret = getField(block, 'RET_TYPE') || 'Void';
      const dob = block.inputList.find(i => i.name === 'DO');
      let doCode = '';
      if (dob && dob.connection) {
        const tgt = dob.connection.targetBlock();
        if (tgt) doCode = genBlockChain(tgt);
      }
      return `pub proc ${name}(${args}) -> ${ret} {\n${indent(doCode, 1)}}\n`;
    }
    case 'lppo_proc_call':
      return `call ${getField(block, 'NAME') || 'main'}();\n`;
    case 'lppo_return':
      return `return ${genValue(block, 'VALUE')};\n`;
    case 'lppo_array':
      return `[${genValue(block, 'LIST')}]`;
    case 'lppo_array_get':
      return `${genValue(block, 'LIST')}[${genValue(block, 'INDEX')}]`;
    case 'lppo_alloc':
      return `alloc ${getField(block, 'VAR_NAME') || 'p'}: ${getField(block, 'TYPE') || 'Int64'};\n`;
    case 'lppo_dealloc':
      return `dealloc ${getField(block, 'VAR_NAME') || 'p'};\n`;
    default:
      return '';
  }
}

function updateSource() {
  if (!workspace) return;
  const top = workspace.getTopBlocks(true);
  let body = '';
  top.forEach(b => { body += genBlockChain(b); });
  const hasProc = top.some(b => b.type === 'lppo_proc_def');
  const source = hasProc ? body : `pub proc main() -> Void {\n${indent(body, 1)}}\n`;
  const pre = document.getElementById('source-code');
  pre.textContent = source;
}

/* ---------------------------------------------------------------- executor */
function setExecStatus(txt) { document.getElementById('exec-status').textContent = txt; }
function appendExec(txt) {
  const out = document.getElementById('exec-output');
  out.textContent += txt;
  out.scrollTop = out.scrollHeight;
}
function clearExec() { document.getElementById('exec-output').textContent = ''; }

async function runCode() {
  if (runningProc) { toast('Already running'); return; }
  const source = document.getElementById('source-code').textContent || document.getElementById('source-code').firstChild.textContent;
  if (!source.trim()) { toast('No code to run'); return; }
  clearExec();
  setExecStatus('Running...');
  const btnStop = document.getElementById('btn-stop');
  const btnRun = document.getElementById('btn-run');
  btnStop.disabled = false; btnRun.disabled = true;
  try {
    const resp = await fetch(`${BACKEND}/run`, {
      method: 'POST', headers: {'Content-Type': 'application/json'},
      body: JSON.stringify({ source })
    });
    const json = await resp.json();
    if (json.output) appendExec(json.output);
    if (json.error) appendExec('STDERR: ' + json.error);
    if (json.code !== 0 && !json.error) appendExec(`\n[exit code ${json.code}]`);
    setExecStatus(json.code === 0 ? 'Finished' : `Failed (exit ${json.code})`);
  } catch (e) {
    appendExec('ERROR: ' + e.message);
    setExecStatus('Error');
  } finally {
    btnStop.disabled = true; btnRun.disabled = false;
    runningProc = null;
  }
}

async function stopCode() {
  try {
    await fetch(`${BACKEND}/stop`, { method: 'POST' });
  } catch (e) {}
  setExecStatus('Stopped');
  document.getElementById('btn-stop').disabled = true;
  document.getElementById('btn-run').disabled = false;
  runningProc = null;
}

/* ---------------------------------------------------------------- examples */
const EXAMPLES = {
  hello: [
    { op: 'create', type: 'lppo_proc_def', id: 'main', x: 40, y: 40, fields: { NAME: 'main', ARGS: '', RET_TYPE: 'Void' } },
    { op: 'create', type: 'lppo_output', id: 'out1' },
    { op: 'connect', parent: 'main', input: 'DO', child: 'out1' },
    { op: 'create', type: 'lppo_string', id: 'str1', fields: { TEXT: '"Hello, LPPO!"' } },
    { op: 'connect', parent: 'out1', input: 'VALUE', child: 'str1' },
  ],
  input: [
    { op: 'create', type: 'lppo_proc_def', id: 'main', x: 40, y: 40, fields: { NAME: 'main', ARGS: '', RET_TYPE: 'Void' } },
    { op: 'create', type: 'lppo_output', id: 'out1' },
    { op: 'connect', parent: 'main', input: 'DO', child: 'out1' },
    { op: 'create', type: 'lppo_string', id: 'str1', fields: { TEXT: '"What is your name?"' } },
    { op: 'connect', parent: 'out1', input: 'VALUE', child: 'str1' },
    { op: 'create', type: 'lppo_input', id: 'inp1', fields: { VAR_NAME: 'name', VAR_TYPE: 'Str' } },
    { op: 'connectNext', parent: 'out1', child: 'inp1' },
    { op: 'create', type: 'lppo_string', id: 'str2', fields: { TEXT: '"Enter your name:"' } },
    { op: 'connect', parent: 'inp1', input: 'PROMPT', child: 'str2' },
    { op: 'create', type: 'lppo_output', id: 'out2' },
    { op: 'connectNext', parent: 'inp1', child: 'out2' },
    { op: 'create', type: 'lppo_string', id: 'str3', fields: { TEXT: '"Hello, "' } },
    { op: 'connect', parent: 'out2', input: 'VALUE', child: 'str3' },
    { op: 'create', type: 'lppo_output', id: 'out3' },
    { op: 'connectNext', parent: 'out2', child: 'out3' },
    { op: 'create', type: 'lppo_var_get', id: 'vg1', fields: { VAR_NAME: 'name' } },
    { op: 'connect', parent: 'out3', input: 'VALUE', child: 'vg1' },
  ],
  conditionals: [
    { op: 'create', type: 'lppo_proc_def', id: 'main', x: 40, y: 40, fields: { NAME: 'main', ARGS: '', RET_TYPE: 'Void' } },
    { op: 'create', type: 'lppo_var_declare', id: 'vd1', fields: { VAR_NAME: 'score', MUT: 'false', VAR_TYPE: 'Int64' } },
    { op: 'connect', parent: 'main', input: 'DO', child: 'vd1' },
    { op: 'create', type: 'lppo_number', id: 'n1', fields: { NUM: '85' } },
    { op: 'connect', parent: 'vd1', input: 'VALUE', child: 'n1' },
    { op: 'create', type: 'lppo_if', id: 'if1' },
    { op: 'connectNext', parent: 'vd1', child: 'if1' },
    { op: 'create', type: 'lppo_compare', id: 'cmp1', fields: { OP: '==' } },
    { op: 'connect', parent: 'if1', input: 'COND', child: 'cmp1' },
    { op: 'create', type: 'lppo_var_get', id: 'vg1', fields: { VAR_NAME: 'score' } },
    { op: 'connect', parent: 'cmp1', input: 'A', child: 'vg1' },
    { op: 'create', type: 'lppo_number', id: 'n2', fields: { NUM: '100' } },
    { op: 'connect', parent: 'cmp1', input: 'B', child: 'n2' },
    { op: 'create', type: 'lppo_output', id: 'out1' },
    { op: 'connect', parent: 'if1', input: 'DO', child: 'out1' },
    { op: 'create', type: 'lppo_string', id: 'str1', fields: { TEXT: '"Grade: Perfect!"' } },
    { op: 'connect', parent: 'out1', input: 'VALUE', child: 'str1' },
  ],
  loops: [
    { op: 'create', type: 'lppo_proc_def', id: 'main', x: 40, y: 40, fields: { NAME: 'main', ARGS: '', RET_TYPE: 'Void' } },
    { op: 'create', type: 'lppo_output', id: 'out1' },
    { op: 'connect', parent: 'main', input: 'DO', child: 'out1' },
    { op: 'create', type: 'lppo_string', id: 'str1', fields: { TEXT: '"For loop:"' } },
    { op: 'connect', parent: 'out1', input: 'VALUE', child: 'str1' },
    { op: 'create', type: 'lppo_for', id: 'for1', fields: { VAR_NAME: 'n', VAR_TYPE: 'Int64' } },
    { op: 'connectNext', parent: 'out1', child: 'for1' },
    { op: 'create', type: 'lppo_number', id: 'n1', fields: { NUM: '10' } },
    { op: 'connect', parent: 'for1', input: 'LIST', child: 'n1' },
    { op: 'create', type: 'lppo_output', id: 'out2' },
    { op: 'connect', parent: 'for1', input: 'DO', child: 'out2' },
    { op: 'create', type: 'lppo_string', id: 'str2', fields: { TEXT: '"  n = "' } },
    { op: 'connect', parent: 'out2', input: 'VALUE', child: 'str2' },
    { op: 'create', type: 'lppo_output', id: 'out3' },
    { op: 'connectNext', parent: 'out2', child: 'out3' },
    { op: 'create', type: 'lppo_var_get', id: 'vg1', fields: { VAR_NAME: 'n' } },
    { op: 'connect', parent: 'out3', input: 'VALUE', child: 'vg1' },
  ],
  functions: [
    { op: 'create', type: 'lppo_proc_def', id: 'add', x: 40, y: 40, fields: { NAME: 'add', ARGS: 'a: Int64, b: Int64', RET_TYPE: 'Int64' } },
    { op: 'create', type: 'lppo_var_declare', id: 'vd1', fields: { VAR_NAME: 'result', MUT: 'false', VAR_TYPE: 'Int64' } },
    { op: 'connect', parent: 'add', input: 'DO', child: 'vd1' },
    { op: 'create', type: 'lppo_math', id: 'math1', fields: { OP: '+' } },
    { op: 'connect', parent: 'vd1', input: 'VALUE', child: 'math1' },
    { op: 'create', type: 'lppo_var_get', id: 'vg1', fields: { VAR_NAME: 'a' } },
    { op: 'connect', parent: 'math1', input: 'A', child: 'vg1' },
    { op: 'create', type: 'lppo_var_get', id: 'vg2', fields: { VAR_NAME: 'b' } },
    { op: 'connect', parent: 'math1', input: 'B', child: 'vg2' },
    { op: 'create', type: 'lppo_return', id: 'ret1' },
    { op: 'connectNext', parent: 'vd1', child: 'ret1' },
    { op: 'create', type: 'lppo_var_get', id: 'vg3', fields: { VAR_NAME: 'result' } },
    { op: 'connect', parent: 'ret1', input: 'VALUE', child: 'vg3' },
    { op: 'create', type: 'lppo_proc_def', id: 'main', x: 40, y: 220, fields: { NAME: 'main', ARGS: '', RET_TYPE: 'Void' } },
    { op: 'create', type: 'lppo_var_declare', id: 'vd2', fields: { VAR_NAME: 'x', MUT: 'false', VAR_TYPE: 'Int64' } },
    { op: 'connect', parent: 'main', input: 'DO', child: 'vd2' },
    { op: 'create', type: 'lppo_number', id: 'n1', fields: { NUM: '5' } },
    { op: 'connect', parent: 'vd2', input: 'VALUE', child: 'n1' },
    { op: 'create', type: 'lppo_var_declare', id: 'vd3', fields: { VAR_NAME: 'y', MUT: 'false', VAR_TYPE: 'Int64' } },
    { op: 'connectNext', parent: 'vd2', child: 'vd3' },
    { op: 'create', type: 'lppo_number', id: 'n2', fields: { NUM: '3' } },
    { op: 'connect', parent: 'vd3', input: 'VALUE', child: 'n2' },
    { op: 'create', type: 'lppo_proc_call', id: 'call1', fields: { NAME: 'add' } },
    { op: 'connectNext', parent: 'vd3', child: 'call1' },
  ],
  arrays: [
    { op: 'create', type: 'lppo_proc_def', id: 'main', x: 40, y: 40, fields: { NAME: 'main', ARGS: '', RET_TYPE: 'Void' } },
    { op: 'create', type: 'lppo_var_declare', id: 'vd1', fields: { VAR_NAME: 'nums', MUT: 'false', VAR_TYPE: 'Arr<Int64>' } },
    { op: 'connect', parent: 'main', input: 'DO', child: 'vd1' },
    { op: 'create', type: 'lppo_array', id: 'arr1' },
    { op: 'connect', parent: 'vd1', input: 'VALUE', child: 'arr1' },
    { op: 'create', type: 'lppo_number', id: 'n1', fields: { NUM: '1' } },
    { op: 'connect', parent: 'arr1', input: 'LIST', child: 'n1' },
    { op: 'create', type: 'lppo_output', id: 'out1' },
    { op: 'connectNext', parent: 'vd1', child: 'out1' },
    { op: 'create', type: 'lppo_array_get', id: 'ag1' },
    { op: 'connect', parent: 'out1', input: 'VALUE', child: 'ag1' },
    { op: 'create', type: 'lppo_var_get', id: 'vg1', fields: { VAR_NAME: 'nums' } },
    { op: 'connect', parent: 'ag1', input: 'LIST', child: 'vg1' },
    { op: 'create', type: 'lppo_number', id: 'n2', fields: { NUM: '0' } },
    { op: 'connect', parent: 'ag1', input: 'INDEX', child: 'n2' },
  ],
  io: [
    { op: 'create', type: 'lppo_proc_def', id: 'main', x: 40, y: 40, fields: { NAME: 'main', ARGS: '', RET_TYPE: 'Void' } },
    { op: 'create', type: 'lppo_output', id: 'out1' },
    { op: 'connect', parent: 'main', input: 'DO', child: 'out1' },
    { op: 'create', type: 'lppo_string', id: 'str1', fields: { TEXT: '"File I/O demo"' } },
    { op: 'connect', parent: 'out1', input: 'VALUE', child: 'str1' },
  ],
  math: [
    { op: 'create', type: 'lppo_proc_def', id: 'main', x: 40, y: 40, fields: { NAME: 'main', ARGS: '', RET_TYPE: 'Void' } },
    { op: 'create', type: 'lppo_output', id: 'out1' },
    { op: 'connect', parent: 'main', input: 'DO', child: 'out1' },
    { op: 'create', type: 'lppo_math', id: 'math1', fields: { OP: '*' } },
    { op: 'connect', parent: 'out1', input: 'VALUE', child: 'math1' },
    { op: 'create', type: 'lppo_number', id: 'n1', fields: { NUM: '10' } },
    { op: 'connect', parent: 'math1', input: 'A', child: 'n1' },
    { op: 'create', type: 'lppo_number', id: 'n2', fields: { NUM: '5' } },
    { op: 'connect', parent: 'math1', input: 'B', child: 'n2' },
  ],
};

function buildExample(spec) {
  workspace.clear();
  const blocks = {};

  // Pass 1: create and initialize all blocks
  spec.forEach(op => {
    if (op.op !== 'create') return;
    const block = workspace.newBlock(op.type);
    block.initSvg();
    block.render();
    if (op.fields) {
      Object.entries(op.fields).forEach(([name, value]) => {
        const field = block.getField(name);
        if (!field) return;
        if (field.constructor && field.constructor.name && field.constructor.name.includes('FieldVariable')) {
          const varMap = workspace.getVariableMap();
          let variable = varMap.getVariable(value);
          if (!variable) variable = varMap.createVariable(value);
          field.setValue(variable);
        } else {
          field.setValue(value);
        }
      });
    }
    blocks[op.id] = block;
  });

  // Pass 2: connect all blocks
  spec.forEach(op => {
    if (op.op === 'connect') {
      const parent = blocks[op.parent];
      const child = blocks[op.child];
      const input = parent.getInput(op.input);
      if (input && input.connection) {
        if (child.outputConnection) {
          child.outputConnection.connect(input.connection);
        } else if (child.previousConnection) {
          child.previousConnection.connect(input.connection);
        }
      }
    } else if (op.op === 'connectNext') {
      const parent = blocks[op.parent];
      const child = blocks[op.child];
      if (parent.nextConnection && child.previousConnection) {
        child.previousConnection.connect(parent.nextConnection);
      }
    }
  });

  // Pass 3: position top-level blocks
  spec.forEach(op => {
    if (op.op !== 'create') return;
    const block = blocks[op.id];
    if (op.x !== undefined && op.y !== undefined) {
      block.moveBy(op.x, op.y);
    }
  });

  scheduleSourceUpdate();
  toast('Loaded example');
}

function loadExample(name) {
  const spec = EXAMPLES[name];
  if (!spec) return;
  try {
    buildExample(spec);
    toast('Loaded example: ' + name);
  } catch (e) {
    toast('Failed to load example: ' + e.message);
    console.error(e);
  }
}
/* ---------------------------------------------------------------- file ops */
function copySource() {
  const pre = document.getElementById('source-code');
  const text = pre.textContent || (pre.firstChild ? pre.firstChild.textContent : '');
  navigator.clipboard.writeText(text).then(() => toast('Source copied'), () => toast('Copy failed'));
}

function downloadSource() {
  const pre = document.getElementById('source-code');
  const text = pre.textContent || (pre.firstChild ? pre.firstChild.textContent : '');
  const blob = new Blob([text], { type: 'text/x-lppo' });
  const url = URL.createObjectURL(blob);
  const a = document.createElement('a');
  a.href = url; a.download = 'program.lppo'; a.click();
  URL.revokeObjectURL(url);
  toast('Downloaded program.lppo');
}

/* ---------------------------------------------------------------- toast */
function toast(msg) {
  const el = document.getElementById('toast');
  el.textContent = msg;
  el.classList.add('show');
  setTimeout(() => el.classList.remove('show'), 2000);
}

/* ---------------------------------------------------------------- boot */
document.addEventListener('DOMContentLoaded', init);
