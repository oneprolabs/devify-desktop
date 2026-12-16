import assert from 'node:assert/strict';
import fs from 'node:fs';
const read = path => fs.readFileSync(new URL(`../${path}`, import.meta.url), 'utf8');
const skill = read('skills/aimychats/SKILL.md');
const cloud = read('src-tauri/src/mcp/cloud.rs');
for (const tool of ['get_cloud_context','list_todos','get_todo','list_reports','get_report','list_topics','get_topic','list_topic_reports']) {
  assert.ok(skill.includes(`aimychats_${tool}`), `bundled Skill must document aimychats_${tool}`);
  assert.ok(cloud.includes(`aimychats_${tool}`));
}
for (const command of ['cloud-context','todos','todo','reports','report','topics','topic','topic-reports']) {
  assert.ok(skill.includes(`aimychats-cli ${command}`), `missing CLI example ${command}`);
}
assert.match(skill, /source_info\.subscription_id/);
assert.match(skill, /50/);
assert.match(skill, /digest.*不是.*我的待办/);
assert.match(skill, /云端.*远程读取/);
assert.ok(read('src/features/agents/AgentAccess.tsx').includes("t('使用智能体访问 AIMyChats')"));
assert.ok(read('src/features/agents/AgentAccess.tsx').includes('服务端用当前桌面账号校验编辑权限'));
assert.ok(read('src/features/agents/AgentUsage.tsx').includes('已经生成的上周周报'));

assert.match(skill, /\| 查事件、查待办、查已经生成的报告 \| 已安装且配置的 `aimychats-cloud`/);
assert.match(skill, /先用 `aimychats-cloud` 找事件，再用桌面 `aimychats` 查对应原文/);
assert.match(skill, /桌面 Skill 没有直接查事件的工具/);
assert.match(skill, /结果为空时.*不自动改用另一来源/);
assert.match(skill, /\| 关闭已生成的事件.*\| 桌面 `aimychats`/);
assert.match(skill, /complete-event --space SPACE --id ID --completion-ref REF/);
assert.match(skill, /aimychats_complete_event/);
assert.match(skill, /同名.*先请用户确认.*不写入/);
assert.match(skill, /尚有未检查的匹配页.*不能把第一页/);
assert.match(skill, /最终编辑权限由服务端按具体事件校验/);
assert.match(skill, /不代表用户同意/);
assert.match(cloud, /仅表示当前桌面入口允许发起单条事件完成请求/);
assert.ok(skill.includes('`completion_unconfirmed`'));
assert.ok(skill.includes('todo --space SPACE --id ID --completion-ref REF --json'));
assert.match(skill, /`event_changed`.*重新确认/);
assert.ok(!skill.includes('只有详情仍返回原 `completion_ref`'));
assert.match(skill, /同一事件详情返回的 `completion_ref`，不要猜测/);
console.log('Cloud Skill discovery, CLI examples, event completion guardrails, and Agent UI copy are aligned.');
