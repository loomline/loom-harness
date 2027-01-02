-- Bundled loom-swarm extension: coordinator-only multi-agent swarm
-- orchestration backed by the shared board, subagent control, and lazy timer
-- host services.
--
-- Swarm discipline:
--   * The coordinator splits work, posts public @mention briefs on the shared
--     board, judges verifier findings, and reports final results.
--   * Workers communicate on the public board rather than private DMs.
--   * Verifier coverage targets ceil(worker_count / verifier_ratio) where
--     verifier_ratio defaults to 3 (configurable 2..4).
--   * The @monitor silence timer resets on non-monitor board activity and
--     posts a public reminder naming stalled members when it fires.

local DEFAULT_CONFIG = {
  verifier_ratio = 3,
  monitor_silence_ms = 120000,
  default_workspace = "inherit",
  worker_model = nil,
  monitor_enabled = true,
}

local MONITOR_TIMER_TAG = "swarm.monitor.silence"
local STATE_KEY = "loom:swarm:state"

local function default_swarm_state()
  return {
    title = "swarm",
    board_id = "swarm-default",
    members = {},
    member_order = {},
    groups = {},
    monitor_timer_id = nil,
    last_activity_seq = 0,
    last_activity_sender = nil,
  }
end

local swarm_state = default_swarm_state()

local function trim(text)
  if type(text) ~= "string" then
    return ""
  end
  return (text:match("^%s*(.-)%s*$")) or ""
end

local function event_scope(ev)
  if type(ev) == "table" and type(ev.scope) == "table" then
    return ev.scope
  end
  return {}
end

local function event_agent_kind(ev, ctx)
  if type(ev) == "table" and type(ev.agent_kind) == "string" then
    return ev.agent_kind
  end
  local scope = event_scope(ev)
  if type(scope.agent_kind) == "string" then
    return scope.agent_kind
  end
  if type(ctx) == "table" then
    if type(ctx.agent_kind) == "string" then
      return ctx.agent_kind
    end
    if type(ctx.scope) == "table" and type(ctx.scope.agent_kind) == "string" then
      return ctx.scope.agent_kind
    end
  end
  return "main"
end

local function is_main_event(ev, ctx)
  return event_agent_kind(ev, ctx) ~= "subagent"
end

local function is_integer(value)
  return type(value) == "number" and math.floor(value) == value
end

local function sanitize_id(raw, fallback)
  local text = trim(raw)
  if text == "" then
    return fallback
  end
  local cleaned = text:gsub("[^%w%-_]", "-")
  cleaned = cleaned:gsub("%-+", "-"):gsub("^%-+", ""):gsub("%-+$", "")
  if cleaned == "" then
    return fallback
  end
  return cleaned
end

local function effective_config(ctx)
  local raw = (type(ctx) == "table" and type(ctx.config) == "table") and ctx.config or {}

  local verifier_ratio = DEFAULT_CONFIG.verifier_ratio
  if is_integer(raw.verifier_ratio) and raw.verifier_ratio >= 2 and raw.verifier_ratio <= 4 then
    verifier_ratio = raw.verifier_ratio
  end

  local monitor_silence_ms = DEFAULT_CONFIG.monitor_silence_ms
  if is_integer(raw.monitor_silence_ms) and raw.monitor_silence_ms >= 1 then
    monitor_silence_ms = raw.monitor_silence_ms
  end

  local default_workspace = DEFAULT_CONFIG.default_workspace
  if raw.default_workspace == "inherit" or raw.default_workspace == "branch" then
    default_workspace = raw.default_workspace
  end

  local worker_model = DEFAULT_CONFIG.worker_model
  if type(raw.worker_model) == "string" and trim(raw.worker_model) ~= "" then
    worker_model = trim(raw.worker_model)
  end

  local monitor_enabled = DEFAULT_CONFIG.monitor_enabled
  if type(raw.monitor_enabled) == "boolean" then
    monitor_enabled = raw.monitor_enabled
  end

  return {
    verifier_ratio = verifier_ratio,
    monitor_silence_ms = monitor_silence_ms,
    default_workspace = default_workspace,
    worker_model = worker_model,
    monitor_enabled = monitor_enabled,
  }
end

local function ensure_board_id(ctx)
  if type(ctx) == "table" and type(ctx.session_id) == "string" and trim(ctx.session_id) ~= "" then
    local expected = "swarm-" .. sanitize_id(ctx.session_id, "default")
    if swarm_state.board_id == "swarm-default" then
      swarm_state.board_id = expected
    end
  end
  return swarm_state.board_id
end

local function is_member_active(member)
  return member ~= nil and member.status ~= "killed" and member.status ~= "completed"
end

local function is_member_switchable(member)
  return member ~= nil
    and (member.status == "waiting" or member.status == "idle" or member.status == "paused")
end

local function active_member_names()
  local out = {}
  for i = 1, #swarm_state.member_order do
    local name = swarm_state.member_order[i]
    local member = swarm_state.members[name]
    if is_member_active(member) and member.role ~= "monitor" then
      out[#out + 1] = name
    end
  end
  return out
end

local function compute_counts(cfg)
  local worker_count = 0
  local verifier_count = 0
  local monitor_count = 0
  local active_count = 0

  for i = 1, #swarm_state.member_order do
    local name = swarm_state.member_order[i]
    local member = swarm_state.members[name]
    if is_member_active(member) then
      active_count = active_count + 1
      if member.role == "verifier" then
        verifier_count = verifier_count + 1
      elseif member.role == "monitor" then
        monitor_count = monitor_count + 1
      else
        worker_count = worker_count + 1
      end
    end
  end

  local required_verifiers = 0
  if worker_count > 0 then
    required_verifiers = math.ceil(worker_count / cfg.verifier_ratio)
  end
  local verifier_deficit = required_verifiers - verifier_count
  if verifier_deficit < 0 then
    verifier_deficit = 0
  end

  return {
    worker_count = worker_count,
    verifier_count = verifier_count,
    monitor_count = monitor_count,
    active_count = active_count,
    required_verifiers = required_verifiers,
    verifier_deficit = verifier_deficit,
  }
end

local function member_list()
  local list = {}
  for i = 1, #swarm_state.member_order do
    local name = swarm_state.member_order[i]
    local m = swarm_state.members[name]
    if m ~= nil then
      list[#list + 1] = {
        name = m.name,
        role = m.role,
        definition = m.definition,
        child_session_id = m.child_session_id,
        model = m.model,
        workspace = m.workspace,
        status = m.status,
        group = m.group,
        conflicted_files = m.conflicted_files,
      }
    end
  end
  return list
end

local function persist_state()
  local snapshot = {
    title = swarm_state.title,
    board_id = swarm_state.board_id,
    members = member_list(),
    groups = swarm_state.groups,
    monitor_timer_id = swarm_state.monitor_timer_id,
    last_activity_seq = swarm_state.last_activity_seq,
    last_activity_sender = swarm_state.last_activity_sender,
  }
  pcall(loom.set_state, { key = STATE_KEY, value = snapshot })
end

local function build_status(cfg)
  local counts = compute_counts(cfg)
  return {
    title = swarm_state.title,
    board_id = swarm_state.board_id,
    coordinator_only = true,
    verifier_ratio = cfg.verifier_ratio,
    monitor_silence_ms = cfg.monitor_silence_ms,
    monitor_enabled = cfg.monitor_enabled,
    monitor_timer_id = swarm_state.monitor_timer_id,
    default_workspace = cfg.default_workspace,
    worker_model = cfg.worker_model,
    worker_count = counts.worker_count,
    verifier_count = counts.verifier_count,
    monitor_count = counts.monitor_count,
    active_count = counts.active_count,
    required_verifiers = counts.required_verifiers,
    verifier_deficit = counts.verifier_deficit,
    members = member_list(),
    groups = swarm_state.groups,
    last_activity_seq = swarm_state.last_activity_seq,
    last_activity_sender = swarm_state.last_activity_sender,
  }
end

local function arm_or_reset_monitor(ctx, cfg)
  if not cfg.monitor_enabled then
    return nil
  end
  local stalled = active_member_names()
  if #stalled == 0 then
    return nil
  end
  if swarm_state.monitor_timer_id ~= nil then
    local ok = pcall(function()
      ctx.invoke("timer", "reset", {
        timer_id = swarm_state.monitor_timer_id,
        delay_ms = cfg.monitor_silence_ms,
      })
    end)
    if ok then
      return swarm_state.monitor_timer_id
    end
    swarm_state.monitor_timer_id = nil
  end
  local scheduled = ctx.invoke("timer", "schedule", {
    tag = MONITOR_TIMER_TAG,
    delay_ms = cfg.monitor_silence_ms,
    payload = {
      board_id = swarm_state.board_id,
      title = swarm_state.title,
    },
  })
  if type(scheduled) == "table" and type(scheduled.timer_id) == "string" then
    swarm_state.monitor_timer_id = scheduled.timer_id
  end
  return swarm_state.monitor_timer_id
end

local function cancel_monitor(ctx)
  if swarm_state.monitor_timer_id == nil then
    return
  end
  local id = swarm_state.monitor_timer_id
  swarm_state.monitor_timer_id = nil
  pcall(function()
    ctx.invoke("timer", "cancel", { timer_id = id })
  end)
end

local function normalize_role(raw_role, raw_definition)
  local role = trim(raw_role):lower()
  if role == "verifier" or role == "monitor" or role == "worker" then
    return role
  end
  local def = trim(raw_definition):lower()
  if def == "swarm-verifier" then
    return "verifier"
  elseif def == "swarm-monitor" then
    return "monitor"
  end
  return "worker"
end

local function default_definition_for_role(role)
  if role == "verifier" then
    return "swarm-verifier"
  elseif role == "monitor" then
    return "swarm-monitor"
  end
  return "swarm-worker"
end

local function rehydrate_state(ctx)
  if type(ctx) ~= "table" or type(ctx.read_entries) ~= "function" then
    return
  end
  local ok, entries = pcall(ctx.read_entries, {})
  if not ok or type(entries) ~= "table" then
    return
  end
  local latest_value = nil
  local latest_revision = nil
  for i = 1, #entries do
    local entry = entries[i]
    if type(entry) == "table" and entry.type == "state" and entry.key == STATE_KEY then
      local revision = tonumber(entry.revision) or 0
      if latest_revision == nil or revision >= latest_revision then
        latest_revision = revision
        latest_value = entry.value
      end
    end
  end
  if type(latest_value) ~= "table" then
    return
  end

  if type(latest_value.title) == "string" and trim(latest_value.title) ~= "" then
    swarm_state.title = trim(latest_value.title)
  end
  if type(latest_value.board_id) == "string" and trim(latest_value.board_id) ~= "" then
    swarm_state.board_id = sanitize_id(latest_value.board_id, swarm_state.board_id)
  end
  if type(latest_value.monitor_timer_id) == "string" and trim(latest_value.monitor_timer_id) ~= "" then
    swarm_state.monitor_timer_id = trim(latest_value.monitor_timer_id)
  end
  if is_integer(latest_value.last_activity_seq) and latest_value.last_activity_seq >= 0 then
    swarm_state.last_activity_seq = latest_value.last_activity_seq
  end
  if type(latest_value.last_activity_sender) == "string" and trim(latest_value.last_activity_sender) ~= "" then
    swarm_state.last_activity_sender = trim(latest_value.last_activity_sender)
  end
  if type(latest_value.members) == "table" then
    for i = 1, #latest_value.members do
      local m = latest_value.members[i]
      if type(m) == "table" and type(m.name) == "string" and trim(m.name) ~= "" then
        local name = trim(m.name)
        local role = normalize_role(m.role, m.definition)
        local conflicted_files = nil
        if type(m.conflicted_files) == "table" then
          conflicted_files = {}
          for j = 1, #m.conflicted_files do
            if type(m.conflicted_files[j]) == "string" then
              conflicted_files[#conflicted_files + 1] = m.conflicted_files[j]
            end
          end
        end
        if swarm_state.members[name] == nil then
          swarm_state.member_order[#swarm_state.member_order + 1] = name
        end
        swarm_state.members[name] = {
          name = name,
          role = role,
          definition = (type(m.definition) == "string" and trim(m.definition) ~= "")
            and trim(m.definition)
            or default_definition_for_role(role),
          child_session_id = (type(m.child_session_id) == "string" and trim(m.child_session_id) ~= "")
            and trim(m.child_session_id)
            or name,
          model = (type(m.model) == "string" and trim(m.model) ~= "") and trim(m.model) or nil,
          workspace = (m.workspace == "inherit" or m.workspace == "branch")
            and m.workspace
            or DEFAULT_CONFIG.default_workspace,
          status = (type(m.status) == "string" and trim(m.status) ~= "") and trim(m.status) or "waiting",
          group = (type(m.group) == "string" and trim(m.group) ~= "") and trim(m.group) or nil,
          conflicted_files = conflicted_files,
        }
      end
    end
  end
  if type(latest_value.groups) == "table" then
    for group_name, member_names in pairs(latest_value.groups) do
      if type(group_name) == "string" and trim(group_name) ~= "" and type(member_names) == "table" then
        local copied = {}
        for i = 1, #member_names do
          if type(member_names[i]) == "string" and trim(member_names[i]) ~= "" then
            copied[#copied + 1] = trim(member_names[i])
          end
        end
        swarm_state.groups[group_name] = copied
      end
    end
  end
end

local function resolve_targets(target)
  local key = trim(target)
  if key == "" then
    return {}, "target `name` (or `target`) is required"
  end
  if key == "all" then
    local out = {}
    for i = 1, #swarm_state.member_order do
      local member = swarm_state.members[swarm_state.member_order[i]]
      if member ~= nil and member.status ~= "killed" then
        out[#out + 1] = member
      end
    end
    return out, nil
  end
  local exact = swarm_state.members[key]
  if exact ~= nil then
    return { exact }, nil
  end
  local group = swarm_state.groups[key]
  if type(group) == "table" and #group > 0 then
    local out = {}
    for i = 1, #group do
      local member = swarm_state.members[group[i]]
      if member ~= nil then
        out[#out + 1] = member
      end
    end
    return out, nil
  end
  return {}, "unknown swarm member or group `" .. key .. "`"
end

local function ensure_member_order(name)
  if swarm_state.members[name] == nil then
    swarm_state.member_order[#swarm_state.member_order + 1] = name
  end
end

local function action_title(args, ctx)
  local cfg = effective_config(ctx)
  ensure_board_id(ctx)
  local title = trim(args.title)
  if title == "" then
    error("swarm action `title` requires a non-empty `title` string")
  end
  swarm_state.title = title
  if type(args.board_id) == "string" and trim(args.board_id) ~= "" then
    swarm_state.board_id = sanitize_id(args.board_id, swarm_state.board_id)
  end
  persist_state()
  return build_status(cfg)
end

local function action_add(args, ctx)
  local cfg = effective_config(ctx)
  local board_id = ensure_board_id(ctx)
  if type(args.board_id) == "string" and trim(args.board_id) ~= "" then
    board_id = sanitize_id(args.board_id, board_id)
    swarm_state.board_id = board_id
  end

  local base_name = trim(args.name)
  if base_name == "" then
    error("swarm action `add` requires a non-empty `name`")
  end

  local role = normalize_role(args.role, args.definition)
  local definition = trim(args.definition)
  if definition == "" then
    definition = default_definition_for_role(role)
  end

  local workspace = cfg.default_workspace
  if args.workspace == "inherit" or args.workspace == "branch" then
    workspace = args.workspace
  elseif args.workspace ~= nil then
    error("swarm action `add`: `workspace` must be 'inherit' or 'branch'")
  end

  local model = cfg.worker_model
  if type(args.model) == "string" and trim(args.model) ~= "" then
    model = trim(args.model)
  end

  local shared_brief = trim(args.brief)
  if shared_brief == "" then
    shared_brief = trim(args.task)
  end

  local entries = {}
  local is_group = false
  if type(args.tasks) == "table" and #args.tasks > 0 then
    is_group = true
    for i = 1, #args.tasks do
      local task_text = trim(args.tasks[i])
      if task_text == "" then
        error("swarm action `add`: `tasks[" .. tostring(i) .. "]` must be a non-empty string")
      end
      entries[#entries + 1] = {
        name = base_name .. "-" .. tostring(i),
        brief = task_text,
        group = base_name,
      }
    end
  elseif args.n ~= nil then
    if not is_integer(args.n) or args.n < 1 then
      error("swarm action `add`: `n` must be an integer >= 1")
    end
    is_group = true
    local brief_base = (shared_brief ~= "") and shared_brief or ("Assigned task for " .. base_name)
    for i = 1, args.n do
      entries[#entries + 1] = {
        name = base_name .. "-" .. tostring(i),
        brief = "[" .. tostring(i) .. "/" .. tostring(args.n) .. "] " .. brief_base,
        group = base_name,
      }
    end
  else
    local brief = (shared_brief ~= "") and shared_brief or ("Assigned task for " .. base_name)
    entries[#entries + 1] = {
      name = base_name,
      brief = brief,
      group = nil,
    }
  end

  local group_members = {}
  local added = {}
  for i = 1, #entries do
    local item = entries[i]
    ctx.invoke("board", "register_member", {
      board_id = board_id,
      member_id = item.name,
    })

    local spawn_params = {
      definition = definition,
      name = item.name,
      prompt = item.brief .. "\n\nPost all updates, blockers, and final results publicly on board `" .. board_id .. "` (no private DMs).",
      workspace = workspace,
      board_id = board_id,
      role = role,
    }
    if model ~= nil then
      spawn_params.model = model
    end

    local spawn_res = ctx.invoke("subagent", "spawn", spawn_params)
    local child_session_id = item.name
    if type(spawn_res) == "table" and type(spawn_res.child_session_id) == "string" and trim(spawn_res.child_session_id) ~= "" then
      child_session_id = spawn_res.child_session_id
    end

    local post_res = ctx.invoke("board", "post", {
      board_id = board_id,
      sender = "coordinator",
      recipients = { item.name },
      body = "@" .. item.name .. " " .. item.brief,
      metadata = {
        kind = "brief",
        role = role,
        workspace = workspace,
        group = item.group,
      },
    })
    if type(post_res) == "table" and is_integer(post_res.seq) then
      swarm_state.last_activity_seq = post_res.seq
      swarm_state.last_activity_sender = "coordinator"
    end

    ensure_member_order(item.name)
    swarm_state.members[item.name] = {
      name = item.name,
      role = role,
      definition = definition,
      child_session_id = child_session_id,
      model = model,
      workspace = workspace,
      status = "waiting",
      group = item.group,
      conflicted_files = nil,
    }
    added[#added + 1] = {
      name = item.name,
      role = role,
      definition = definition,
      child_session_id = child_session_id,
      model = model,
      workspace = workspace,
    }
    if is_group then
      group_members[#group_members + 1] = item.name
    end
  end

  if is_group then
    swarm_state.groups[base_name] = group_members
    ctx.invoke("board", "register_group", {
      board_id = board_id,
      group = base_name,
      members = group_members,
    })
  end

  arm_or_reset_monitor(ctx, cfg)
  persist_state()

  local status = build_status(cfg)
  status.added = added
  return status
end

local function action_post(args, ctx)
  local cfg = effective_config(ctx)
  local board_id = ensure_board_id(ctx)
  if type(args.board_id) == "string" and trim(args.board_id) ~= "" then
    board_id = sanitize_id(args.board_id, board_id)
    swarm_state.board_id = board_id
  end

  local body = trim(args.body)
  if body == "" then
    body = trim(args.brief)
  end
  if body == "" then
    error("swarm action `post` requires non-empty `body`")
  end

  local sender = trim(args.sender)
  if sender == "" then
    sender = "coordinator"
  end

  local recipients = {}
  if type(args.recipients) == "table" then
    for i = 1, #args.recipients do
      local rec = trim(args.recipients[i])
      if rec ~= "" then
        recipients[#recipients + 1] = rec
      end
    end
  end

  local payload = {
    board_id = board_id,
    sender = sender,
    body = body,
    metadata = {
      kind = "swarm_post",
    },
  }
  if #recipients > 0 then
    payload.recipients = recipients
  end
  if is_integer(args.reply_to) and args.reply_to >= 0 then
    payload.reply_to = args.reply_to
  end

  local post = ctx.invoke("board", "post", payload)
  if type(post) == "table" and is_integer(post.seq) then
    swarm_state.last_activity_seq = post.seq
    swarm_state.last_activity_sender = sender
  end

  if sender ~= "monitor" then
    arm_or_reset_monitor(ctx, cfg)
  end
  persist_state()

  return {
    ok = true,
    board_id = board_id,
    post = post,
    monitor_timer_id = swarm_state.monitor_timer_id,
  }
end

local function action_model(args, ctx)
  local cfg = effective_config(ctx)
  local board_id = ensure_board_id(ctx)
  local target_key = trim(args.target)
  if target_key == "" then
    target_key = trim(args.name)
  end
  local new_model = trim(args.model)
  if new_model == "" then
    error("swarm action `model` requires non-empty `model`")
  end

  local targets, err = resolve_targets(target_key)
  if err ~= nil then
    error(err)
  end

  for i = 1, #targets do
    if not is_member_switchable(targets[i]) then
      error(
        "cannot switch model for `"
          .. targets[i].name
          .. "` while status is `"
          .. tostring(targets[i].status)
          .. "` (expected waiting, idle, or paused)"
      )
    end
  end

  local switched = {}
  local mentions = {}
  for i = 1, #targets do
    local member = targets[i]
    ctx.invoke("subagent", "switch_model", {
      child_session_id = member.child_session_id,
      name = member.name,
      model = new_model,
      preserve_context = true,
    })
    member.model = new_model
    switched[#switched + 1] = {
      name = member.name,
      child_session_id = member.child_session_id,
      model = new_model,
    }
    mentions[#mentions + 1] = "@" .. member.name
  end

  ctx.invoke("board", "post", {
    board_id = board_id,
    sender = "coordinator",
    recipients = (function()
      local names = {}
      for i = 1, #switched do
        names[i] = switched[i].name
      end
      return names
    end)(),
    body = table.concat(mentions, " ") .. " switched model to `" .. new_model .. "` (context preserved).",
    metadata = {
      kind = "model_switch",
      model = new_model,
    },
  })

  persist_state()
  return {
    ok = true,
    model = new_model,
    switched = switched,
  }
end

local function extract_conflicts(stop_res)
  if type(stop_res) ~= "table" then
    return nil, nil
  end
  local has_flag = stop_res.conflict == true
    or stop_res.status == "conflict"
    or stop_res.outcome == "conflict"
  local files = {}
  if type(stop_res.conflicted_files) == "table" then
    for i = 1, #stop_res.conflicted_files do
      if type(stop_res.conflicted_files[i]) == "string" then
        files[#files + 1] = stop_res.conflicted_files[i]
      end
    end
  end
  if has_flag or #files > 0 then
    local detail = (type(stop_res.detail) == "string" and trim(stop_res.detail) ~= "")
      and trim(stop_res.detail)
      or "worktree merge conflict; worktree preserved"
    return files, detail
  end
  return nil, nil
end

local function action_kill(args, ctx)
  local cfg = effective_config(ctx)
  local board_id = ensure_board_id(ctx)
  local target_key = trim(args.target)
  if target_key == "" then
    target_key = trim(args.name)
  end

  local targets, err = resolve_targets(target_key)
  if err ~= nil then
    error(err)
  end

  local killed = {}
  local conflicts = {}
  for i = 1, #targets do
    local member = targets[i]
    if member.status ~= "killed" then
      local stop_res = ctx.invoke("subagent", "stop", {
        child_session_id = member.child_session_id,
        name = member.name,
        mode = "kill",
        land_worktree = (member.workspace == "branch"),
      })
      local conflict_files, detail = extract_conflicts(stop_res)
      if conflict_files ~= nil then
        member.status = "conflict"
        member.conflicted_files = conflict_files
        conflicts[#conflicts + 1] = {
          name = member.name,
          child_session_id = member.child_session_id,
          conflicted_files = conflict_files,
          detail = detail,
        }
        ctx.invoke("board", "post", {
          board_id = board_id,
          sender = "coordinator",
          recipients = { member.name },
          body = "@coordinator @"
            .. member.name
            .. " kill refused due to worktree merge conflict; worktree preserved. Conflicted files: "
            .. table.concat(conflict_files, ", "),
          metadata = {
            kind = "worktree_conflict",
            conflicted_files = conflict_files,
          },
        })
      else
        member.status = "killed"
        member.conflicted_files = nil
        killed[#killed + 1] = member.name
      end
    end
  end

  if #active_member_names() == 0 then
    cancel_monitor(ctx)
  end
  persist_state()

  local status = build_status(cfg)
  status.ok = (#conflicts == 0)
  status.killed_count = #killed
  status.conflict_count = #conflicts
  status.killed = (#killed > 0) and killed or nil
  status.conflicts = (#conflicts > 0) and conflicts or nil
  return status
end

local function format_command_summary(cfg)
  local st = build_status(cfg)
  local lines = {
    "Swarm: " .. st.title .. " (board: " .. st.board_id .. ")",
    "Coordinator-only discipline: public board briefs, no private DMs.",
    "Workers: "
      .. tostring(st.worker_count)
      .. " | Verifiers: "
      .. tostring(st.verifier_count)
      .. "/"
      .. tostring(st.required_verifiers)
      .. " (ratio 1:"
      .. tostring(st.verifier_ratio)
      .. ")",
    "Default workspace: "
      .. st.default_workspace
      .. " | Monitor: "
      .. (st.monitor_enabled and ("enabled (" .. tostring(st.monitor_silence_ms) .. "ms)") or "disabled"),
  }
  if st.worker_model ~= nil then
    lines[#lines + 1] = "Worker model: " .. st.worker_model
  end
  if st.verifier_deficit > 0 then
    lines[#lines + 1] = "Verifier deficit: add " .. tostring(st.verifier_deficit) .. " @verifier member(s)"
  end
  lines[#lines + 1] = "Tool actions: title, status, add, post, model, kill"
  return table.concat(lines, "\n")
end

loom.register_command({
  name = "swarm",
  description = "Show active Swarm roster, verifier ratio, and monitor watchdog status",
  argument_hint = "[status|title <name>]",
  execute = function(args, ctx)
    local cfg = effective_config(ctx)
    ensure_board_id(ctx)
    local trimmed = trim(args or "")
    local new_title = trimmed:match("^title%s+(.+)$")
    if new_title ~= nil and trim(new_title) ~= "" then
      swarm_state.title = trim(new_title)
      persist_state()
    end
    return format_command_summary(cfg)
  end,
})

loom.register_tool({
  name = "swarm",
  description = "Coordinator-only swarm orchestration tool for managing named/numbered workers, public board briefs, @verifier ratio tracking, @monitor silence watchdog, model switching, and conflict-safe branch worker shutdown.",
  scope = "main",
  execution_mode = "sequential",
  schema = {
    type = "object",
    properties = {
      action = {
        type = "string",
        enum = { "title", "status", "add", "post", "model", "kill" },
        description = "Swarm orchestration action to perform.",
      },
      title = { type = "string", description = "Swarm title for `title`." },
      board_id = { type = "string", description = "Optional explicit shared board identifier." },
      name = { type = "string", description = "Member or group base name." },
      target = { type = "string", description = "Member name, group name, or `all` for `model`/`kill`." },
      role = {
        type = "string",
        enum = { "worker", "verifier", "monitor" },
        description = "Swarm member role for `add`.",
      },
      definition = { type = "string", description = "Optional subagent definition override for `add`." },
      n = { type = "integer", minimum = 1, description = "Number of members to spawn in a numbered group (`<name>-1..n`)." },
      task = { type = "string", description = "Public brief text for `add`." },
      brief = { type = "string", description = "Alias for `task` in `add` or message body in `post`." },
      tasks = {
        type = "array",
        items = { type = "string" },
        description = "Per-member briefs spawning `<name>-1..k` for `add`.",
      },
      body = { type = "string", description = "Public board message body for `post`." },
      sender = { type = "string", description = "Sender identity for `post` (defaults to `coordinator`)." },
      recipients = {
        type = "array",
        items = { type = "string" },
        description = "Optional explicit recipients for `post`.",
      },
      reply_to = { type = "integer", minimum = 0, description = "Optional post sequence number replied to." },
      workspace = {
        type = "string",
        enum = { "inherit", "branch" },
        description = "Workspace isolation mode for `add`.",
      },
      model = { type = "string", description = "Model identifier for `add` or `model`." },
    },
    required = { "action" },
    additionalProperties = false,
  },
  execute = function(args, ctx)
    local action = (type(args) == "table") and trim(args.action) or ""
    if action == "title" then
      return loom.json.encode(action_title(args, ctx))
    elseif action == "status" then
      local cfg = effective_config(ctx)
      ensure_board_id(ctx)
      return loom.json.encode(build_status(cfg))
    elseif action == "add" then
      return loom.json.encode(action_add(args, ctx))
    elseif action == "post" then
      return loom.json.encode(action_post(args, ctx))
    elseif action == "model" then
      return loom.json.encode(action_model(args, ctx))
    elseif action == "kill" then
      return loom.json.encode(action_kill(args, ctx))
    end
    error("unknown swarm action `" .. action .. "` (expected title, status, add, post, model, or kill)")
  end,
})

loom.on("session_start", function(ev, ctx)
  if not is_main_event(ev, ctx) then
    return nil
  end
  -- Always clear previous session state before attempting rehydration so a new
  -- session never inherits an earlier session's board_id, roster, or timer.
  swarm_state = default_swarm_state()
  rehydrate_state(ctx)
  ensure_board_id(ctx)
  return nil
end)

loom.on("board_posted", function(event, ctx)
  if type(event) ~= "table" then
    return nil
  end
  local cfg = effective_config(ctx)
  local board_id = ensure_board_id(ctx)
  if event.board_id ~= board_id then
    return nil
  end
  if event.sender == "monitor" then
    return nil
  end
  if is_integer(event.seq) and event.seq > swarm_state.last_activity_seq then
    swarm_state.last_activity_seq = event.seq
    swarm_state.last_activity_sender = event.sender
  end
  if cfg.monitor_enabled and #active_member_names() > 0 then
    arm_or_reset_monitor(ctx, cfg)
  end
  return nil
end)

loom.on("timer_fired", function(event, ctx)
  if type(event) ~= "table" or event.tag ~= MONITOR_TIMER_TAG then
    return nil
  end
  local cfg = effective_config(ctx)
  local board_id = ensure_board_id(ctx)
  if type(event.payload) == "table" and type(event.payload.board_id) == "string" and event.payload.board_id ~= board_id then
    return nil
  end
  if swarm_state.monitor_timer_id == event.timer_id then
    swarm_state.monitor_timer_id = nil
  end
  if not cfg.monitor_enabled then
    return nil
  end
  local stalled = active_member_names()
  if #stalled == 0 then
    return nil
  end
  local mentions = {}
  for i = 1, #stalled do
    mentions[i] = "@" .. stalled[i]
  end
  ctx.invoke("board", "post", {
    board_id = board_id,
    sender = "monitor",
    recipients = stalled,
    body = "@monitor silence watchdog fired after "
      .. tostring(cfg.monitor_silence_ms)
      .. "ms with no board activity. Waiting on: "
      .. table.concat(mentions, ", "),
    metadata = {
      kind = "silence_reminder",
      source = "swarm_monitor",
      timer_id = event.timer_id,
      stalled = stalled,
    },
  })
  persist_state()
  return nil
end)
