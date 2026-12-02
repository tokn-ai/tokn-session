-- Minimal projection of the v4.0.0 schema and native writer shapes at
-- a4b4445141eb7d3b3e99eada9292775383bfc44e. Sanitized, source-derived test data;
-- not a native capture. Canonical fields deliberately disagree with rollback
-- snapshots, and sequence deliberately disagrees with timestamps and IDs.
create table session (
  id text primary key, parent_id text, directory text not null, title text,
  time_created integer not null, time_updated integer not null, time_deleted integer,
  task_type text not null default 'interactive', revert text
);
create table message (
  id text primary key, session_id text not null, time_created integer not null,
  time_updated integer not null, data text not null, sequence integer
);
create table part (
  id text primary key, message_id text not null, session_id text not null,
  time_created integer not null, time_updated integer not null, data text not null, sequence integer
);
create table session_entry (
  id text primary key, session_id text not null, type text not null,
  time_created integer not null, time_updated integer not null, data text not null
);
create table schema_migration (id text primary key, checksum text not null, app_version text, time_applied integer not null);
insert into schema_migration values ('0020_provider_model_selection', 'fixture', '4.0.0', 1);
insert into session (id,parent_id,directory,title,time_created,time_updated,time_deleted) values ('sess_current', null, '/work/zcode-current', '', 1, 2000, null);
insert into session_entry values (
  'entry_model', 'sess_current', 'runtime/model_selection', 50, 50,
  '{"modelSelection":{"providerId":"current","modelId":"initial","options":{"reasoningLevel":"high"}},"providerId":"stale","modelId":"rollback","thoughtLevel":"low"}'
);
insert into message values (
  'hidden', 'sess_current', 300, 300,
  '{"role":"user","modelSelection":{"providerId":"internal","modelId":"reminder"},"semantics":{"kind":"system_reminder","uiVisibility":"hidden","transcriptVisibility":"hidden","providerVisibility":"visible"}}', 0
);
insert into part values ('hidden_text','hidden','sess_current',300,300,'{"type":"text","text":"private model reminder"}',0);
insert into message values (
  'z_user', 'sess_current', 1000, 1000,
  '{"role":"user","modelSelection":{"providerId":"current","modelId":"primary","options":{"reasoningLevel":"medium"}},"model":{"providerID":"stale","modelID":"rollback"}}', 1
);
insert into part values ('user_text','z_user','sess_current',1000,1000,'{"type":"text","text":"Visible first prompt"}',0);
insert into message values (
  'a_reply', 'sess_current', 900, 1000,
  '{"role":"assistant","parentID":"z_user","providerId":"current","modelId":"answer","reasoningLevel":"high","providerID":"stale","modelID":"rollback","variant":"low","time":{"created":900,"completed":1000},"finish":"stop","semantics":{"kind":"assistant_response","uiVisibility":"visible","transcriptVisibility":"visible","providerVisibility":"visible"}}', 2
);
insert into part values ('start','a_reply','sess_current',5000,5000,'{"type":"step-start"}',0);
insert into part values ('z_tool','a_reply','sess_current',4000,4000,'{"type":"tool","blockIndex":2,"callID":"call_main","tool":"Bash","state":{"status":"completed","input":{"command":"echo checked"},"output":"checked"}}',1);
insert into part values ('screenshot','a_reply','sess_current',3000,3000,'{"type":"tool","callID":"call_screenshot","tool":"Browser","state":{"status":"completed","input":{"source":"browser_turn_end"},"output":"screenshot"}}',2);
insert into part values ('a_reasoning','a_reply','sess_current',2000,2000,'{"type":"reasoning","blockIndex":0,"text":"Inspect first"}',3);
insert into part values ('image','a_reply','sess_current',1500,1500,'{"type":"file","mime":"image/png","url":"zcode-artifact://sess_current/tool-result-fixture"}',4);
insert into part values ('m_text','a_reply','sess_current',1000,1000,'{"type":"text","blockIndex":1,"text":"Current answer"}',5);
insert into part values ('finish','a_reply','sess_current',500,500,'{"type":"step-finish","reason":"stop","tokens":{"input":11,"output":4,"reasoning":2,"cache":{"read":3,"write":0}}}',6);
insert into message values (
  'b_second', 'sess_current', 800, 800,
  '{"role":"user","modelSelection":{"providerId":"current","modelId":"followup"},"model":{"providerID":"stale","modelID":"rollback"}}', 3
);
insert into part values ('second_text','b_second','sess_current',800,800,'{"type":"text","text":"Visible second prompt"}',0);
insert into session_entry values (
  'entry_clear', 'sess_current', 'runtime/model_selection', 1200, 1200,
  '{"modelSelection":null,"providerId":"stale","modelId":"rollback","thoughtLevel":"low"}'
);
