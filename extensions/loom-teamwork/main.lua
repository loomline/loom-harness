-- Bundled loom-teamwork extension: two-phase multi-agent teamwork orchestration
-- with exclusive file ownership, per-agent scratch directories, milestone gates,
-- orchestrator successor handoff, integrity modes, and templates.
--
-- Enforcement boundary note:
--   Exclusive file ownership and bash write restrictions enforced by the
--   `before_tool_call` hook below are tool-layer enforcement, NOT OS sandboxing.

local DEFAULT_CONFIG = {
  project_dir_template = ".loom/teamwork/{slug}",
  integrity_mode = "development",
  template = "default",
  allow_worker_write_bash = false,
}

local STATE_KEY = "loom:teamwork:state"
local ENFORCEMENT_NOTE = "tool-layer enforcement via before_tool_call, not OS sandboxing"

local INTEGRITY_MODES = {
  development = {
    name = "development",
    description = "Standard iterative engineering with targeted tests and incremental audits.",
    require_full_suite = false,
    allow_placeholders = false,
    audit_strictness = "standard",
    rules = {
      "Run targeted checks covering every modified path.",
      "Do not fabricate test results or hide failures.",
      "Document known gaps explicitly before closing a milestone.",
    },
  },
  demo = {
    name = "demo",
    description = "Reproducible end-to-end demonstration quality with clean error handling and walkthrough evidence.",
    require_full_suite = true,
    allow_placeholders = false,
    audit_strictness = "high",
    rules = {
      "Every demonstrated path must run cleanly without manual intervention.",
      "No stubbed outputs, dead buttons, or unverified claims.",
      "Success auditor verifies reproducible end-to-end execution.",
    },
  },
  benchmark = {
    name = "benchmark",
    description = "Strict evaluation discipline prohibiting hardcoding, data leakage, and unverified metric claims.",
    require_full_suite = true,
    allow_placeholders = false,
    audit_strictness = "strict",
    rules = {
      "Never hardcode benchmark answers or tune on held-out evaluation sets.",
      "Record exact commands, environments, seeds, and raw outputs.",
      "Challenger and auditor independently verify reproducibility.",
    },
  },
}

local TEMPLATES = {
  ["default"] = {
    name = "default",
    description = "Balanced two-phase software project team with sentinel, orchestrator, explorers, workers, critic, challenger, and auditors.",
    roles = {
      "teamwork-sentinel",
      "teamwork-orchestrator",
      "teamwork-explorer",
      "teamwork-worker",
      "teamwork-critic",
      "teamwork-challenger",
      "teamwork-auditor",
      "teamwork-success-auditor",
    },
    allow_worker_write_bash = false,
    recommended_integrity_mode = "development",
    verification_strictness = "standard",
  },
  ["doc-review"] = {
    name = "doc-review",
    description = "Documentation and specification review workflow emphasizing read-only exploration, critique, and factual verification.",
    roles = {
      "teamwork-sentinel",
      "teamwork-orchestrator",
      "teamwork-explorer",
      "teamwork-critic",
      "teamwork-auditor",
      "teamwork-success-auditor",
    },
    allow_worker_write_bash = false,
    recommended_integrity_mode = "demo",
    verification_strictness = "high",
  },
  ["math-proof"] = {
    name = "math-proof",
    description = "Formal reasoning and proof verification workflow pairing adversarial challengers with strict independent auditing.",
    roles = {
      "teamwork-sentinel",
      "teamwork-orchestrator",
      "teamwork-worker",
      "teamwork-challenger",
      "teamwork-critic",
      "teamwork-auditor",
      "teamwork-success-auditor",
    },
    allow_worker_write_bash = false,
    recommended_integrity_mode = "benchmark",
    verification_strictness = "strict",
  },
  ["large-team"] = {
    name = "large-team",
    description = "Large parallel project template with strict disjoint file ownership, frequent milestone handoffs, and layered auditing.",
    roles = {
      "teamwork-sentinel",
      "teamwork-orchestrator",
      "teamwork-explorer",
      "teamwork-worker",
      "teamwork-worker",
      "teamwork-critic",
      "teamwork-challenger",
      "teamwork-auditor",
      "teamwork-success-auditor",
    },
    allow_worker_write_bash = false,
    recommended_integrity_mode = "demo",
    verification_strictness = "strict",
  },
}

local TEMPLATE_ORDER = { "default", "doc-review", "math-proof", "large-team" }
local VALID_MILESTONE_KINDS = {
  request = true,
  plan = true,
  progress = true,
  milestone = true,
}

local teamwork_state = {
  initialized = false,
  phase = "uninitialized",
  slug = nil,
  project_dir = nil,
  board_id = nil,
  scope_id = nil,
  integrity_mode = DEFAULT_CONFIG.integrity_mode,
  template = DEFAULT_CONFIG.template,
  allow_worker_write_bash = DEFAULT_CONFIG.allow_worker_write_bash,
  request_artifact = nil,
  approved_by = nil,
  file_owners = {},
  ownership_by_agent = {},
  agent_order = {},
  milestones = {},
  milestone_seen = {},
}

local function trim(text)
  if type(text) ~= "string" then
    return ""
  end
  return (text:match("^%s*(.-)%s*$")) or ""
end

local function is_valid_slug(slug)
  if type(slug) ~= "string" or slug == "" then
    return false
  end
  if slug:find("..", 1, true) ~= nil or slug:find("/", 1, true) ~= nil or slug:find("\\", 1, true) ~= nil then
    return false
  end
  return slug:match("^[a-zA-Z0-9][a-zA-Z0-9._%-]*$") ~= nil
end

local function normalize_rel_path(raw)
  local text = trim(raw)
  if text == "" then
    return nil, "file path must not be empty"
  end
  text = text:gsub("\\", "/")
  local is_abs = text:sub(1, 1) == "/"
  local parts = {}
  for segment in text:gmatch("[^/]+") do
    if segment == "." or segment == "" then
      -- skip redundant segment
    elseif segment == ".." then
      if #parts == 0 or parts[#parts] == ".." then
        return nil, "path traversal (`..`) is not allowed: " .. raw
      end
      parts[#parts] = nil
    else
      parts[#parts + 1] = segment
    end
  end
  local normalized = table.concat(parts, "/")
  if is_abs then
    normalized = "/" .. normalized
  end
  if normalized == "" then
    return nil, "file path must not be empty"
  end
  return normalized, nil
end

local function effective_config(ctx)
  local raw = (type(ctx) == "table" and type(ctx.config) == "table") and ctx.config or {}

  local project_dir_template = DEFAULT_CONFIG.project_dir_template
  if type(raw.project_dir_template) == "string" and trim(raw.project_dir_template) ~= "" then
    project_dir_template = trim(raw.project_dir_template)
  end

  local integrity_mode = DEFAULT_CONFIG.integrity_mode
  if INTEGRITY_MODES[raw.integrity_mode] ~= nil then
    integrity_mode = raw.integrity_mode
  end

  local template = DEFAULT_CONFIG.template
  if TEMPLATES[raw.template] ~= nil then
    template = raw.template
  end

  local allow_worker_write_bash = DEFAULT_CONFIG.allow_worker_write_bash
  if type(raw.allow_worker_write_bash) == "boolean" then
    allow_worker_write_bash = raw.allow_worker_write_bash
  end

  return {
    project_dir_template = project_dir_template,
    integrity_mode = integrity_mode,
    template = template,
    allow_worker_write_bash = allow_worker_write_bash,
  }
end

local function resolve_project_dir(dir_template, slug)
  local dir = dir_template:gsub("{slug}", slug)
  local normalized, err = normalize_rel_path(dir)
  if err ~= nil then
    error("invalid project_dir_template: " .. err)
  end
  return normalized
end

local function scratch_dir_for(agent_id)
  if teamwork_state.project_dir == nil or trim(agent_id) == "" then
    return nil
  end
  return teamwork_state.project_dir .. "/scratch/" .. agent_id
end

local function is_inside_dir(path, dir)
  if path == nil or dir == nil then
    return false
  end
  local prefix = dir
  if prefix:sub(-1) ~= "/" then
    prefix = prefix .. "/"
  end
  return path == dir or path:sub(1, #prefix) == prefix
end

local function list_copy(items)
  local out = {}
  if type(items) ~= "table" then
    return out
  end
  for i = 1, #items do
    out[#out + 1] = items[i]
  end
  return out
end

local function persist_state()
  local ownership = {}
  for i = 1, #teamwork_state.agent_order do
    local agent_id = teamwork_state.agent_order[i]
    ownership[#ownership + 1] = {
      agent_id = agent_id,
      files = list_copy(teamwork_state.ownership_by_agent[agent_id]),
      scratch_dir = scratch_dir_for(agent_id),
    }
  end
  local snapshot = {
    initialized = teamwork_state.initialized,
    phase = teamwork_state.phase,
    slug = teamwork_state.slug,
    project_dir = teamwork_state.project_dir,
    board_id = teamwork_state.board_id,
    scope_id = teamwork_state.scope_id,
    integrity_mode = teamwork_state.integrity_mode,
    template = teamwork_state.template,
    allow_worker_write_bash = teamwork_state.allow_worker_write_bash,
    milestones = list_copy(teamwork_state.milestones),
    ownership = ownership,
  }
  pcall(loom.set_state, { key = STATE_KEY, value = snapshot })
end

local function build_status()
  local ownership = {}
  local scratch_dirs = {}
  for i = 1, #teamwork_state.agent_order do
    local agent_id = teamwork_state.agent_order[i]
    local scratch = scratch_dir_for(agent_id)
    ownership[agent_id] = list_copy(teamwork_state.ownership_by_agent[agent_id])
    scratch_dirs[agent_id] = scratch
  end
  return {
    initialized = teamwork_state.initialized,
    phase = teamwork_state.phase,
    slug = teamwork_state.slug,
    project_dir = teamwork_state.project_dir,
    board_id = teamwork_state.board_id,
    scope_id = teamwork_state.scope_id,
    integrity_mode = teamwork_state.integrity_mode,
    template = teamwork_state.template,
    allow_worker_write_bash = teamwork_state.allow_worker_write_bash,
    request_artifact = teamwork_state.request_artifact,
    approved_by = teamwork_state.approved_by,
    ownership = ownership,
    scratch_dirs = scratch_dirs,
    milestones = list_copy(teamwork_state.milestones),
    enforcement = ENFORCEMENT_NOTE,
  }
end

local function require_initialized()
  if not teamwork_state.initialized then
    error("teamwork project is not initialized; run action `init` first")
  end
end

local function require_execution_phase(action_name)
  require_initialized()
  if teamwork_state.phase ~= "execution" then
    error(
      "teamwork action `"
        .. action_name
        .. "` is blocked while phase is `"
        .. tostring(teamwork_state.phase)
        .. "`; call `approve_phase` to unlock Phase 2 execution"
    )
  end
end

local function record_milestone_name(name)
  if not teamwork_state.milestone_seen[name] then
    teamwork_state.milestone_seen[name] = true
    teamwork_state.milestones[#teamwork_state.milestones + 1] = name
  end
end

local function copy_template_info(tpl)
  return {
    name = tpl.name,
    description = tpl.description,
    roles = list_copy(tpl.roles),
    allow_worker_write_bash = tpl.allow_worker_write_bash,
    recommended_integrity_mode = tpl.recommended_integrity_mode,
    verification_strictness = tpl.verification_strictness,
  }
end

local function copy_integrity_info(mode)
  return {
    name = mode.name,
    description = mode.description,
    require_full_suite = mode.require_full_suite,
    allow_placeholders = mode.allow_placeholders,
    audit_strictness = mode.audit_strictness,
    rules = list_copy(mode.rules),
  }
end

local function action_templates()
  local templates = {}
  for i = 1, #TEMPLATE_ORDER do
    local name = TEMPLATE_ORDER[i]
    templates[name] = copy_template_info(TEMPLATES[name])
  end
  local integrity_modes = {
    development = copy_integrity_info(INTEGRITY_MODES.development),
    demo = copy_integrity_info(INTEGRITY_MODES.demo),
    benchmark = copy_integrity_info(INTEGRITY_MODES.benchmark),
  }
  return {
    templates = templates,
    integrity_modes = integrity_modes,
    enforcement = ENFORCEMENT_NOTE,
  }
end

local function action_init(args, ctx)
  local cfg = effective_config(ctx)
  local slug = trim(args.slug)
  if not is_valid_slug(slug) then
    error("teamwork action `init` requires a safe non-empty `slug`")
  end
  local request = trim(args.request)
  if request == "" then
    error("teamwork action `init` requires a non-empty `request` brief")
  end

  local integrity_mode = cfg.integrity_mode
  if args.integrity_mode ~= nil then
    if INTEGRITY_MODES[args.integrity_mode] == nil then
      error("unknown integrity_mode `" .. tostring(args.integrity_mode) .. "` (expected development, demo, or benchmark)")
    end
    integrity_mode = args.integrity_mode
  end

  local template = cfg.template
  if args.template ~= nil then
    if TEMPLATES[args.template] == nil then
      error("unknown template `" .. tostring(args.template) .. "` (expected default, doc-review, math-proof, or large-team)")
    end
    template = args.template
  end

  local allow_worker_write_bash = cfg.allow_worker_write_bash
  if type(args.allow_worker_write_bash) == "boolean" then
    allow_worker_write_bash = args.allow_worker_write_bash
  elseif args.template ~= nil and TEMPLATES[template].allow_worker_write_bash ~= nil then
    allow_worker_write_bash = TEMPLATES[template].allow_worker_write_bash
  end

  local project_dir = resolve_project_dir(cfg.project_dir_template, slug)
  local board_id = "teamwork-" .. slug
  if type(args.board_id) == "string" and trim(args.board_id) ~= "" then
    board_id = trim(args.board_id)
  end
  local scope_id = board_id
  if type(args.scope_id) == "string" and trim(args.scope_id) ~= "" then
    scope_id = trim(args.scope_id)
  elseif type(ctx) == "table" and type(ctx.session_id) == "string" and trim(ctx.session_id) ~= "" then
    scope_id = trim(ctx.session_id)
  end

  local artifact = ctx.invoke("artifacts", "put", {
    scope_id = scope_id,
    name = "request",
    kind = "request",
    content = request,
    author = (type(ctx) == "table" and type(ctx.agent_id) == "string") and ctx.agent_id or "teamwork-sentinel",
    metadata = {
      slug = slug,
      project_dir = project_dir,
      board_id = board_id,
      integrity_mode = integrity_mode,
      template = template,
      phase = "interview",
    },
  })

  teamwork_state = {
    initialized = true,
    phase = "interview",
    slug = slug,
    project_dir = project_dir,
    board_id = board_id,
    scope_id = scope_id,
    integrity_mode = integrity_mode,
    template = template,
    allow_worker_write_bash = allow_worker_write_bash,
    request_artifact = artifact,
    approved_by = nil,
    file_owners = {},
    ownership_by_agent = {},
    agent_order = {},
    milestones = {},
    milestone_seen = {},
  }
  record_milestone_name("request")
  persist_state()

  local status = build_status()
  status.ok = true
  status.scratch_root = project_dir .. "/scratch"
  return status
end

local function request_ui_approval(ctx)
  local show_res = ctx.invoke("ui", "show", {
    request = {
      document = {
        title = "Approve Teamwork Phase 2 Execution",
        body = {
          {
            type = "text",
            text = "Project `"
              .. tostring(teamwork_state.slug)
              .. "` (`"
              .. tostring(teamwork_state.project_dir)
              .. "`, integrity mode: "
              .. tostring(teamwork_state.integrity_mode)
              .. ") requests Phase 1 approval to begin Phase 2 execution.",
          },
        },
      },
    },
  })
  if type(show_res) ~= "table" or show_res.id == nil then
    return false, "ui.show did not return a valid handle"
  end
  local wait_res = ctx.invoke("ui", "wait", { handle = show_res })
  if type(wait_res) == "table" and (wait_res.action == "approve" or wait_res.confirmed == true or wait_res.value == "approve") then
    return true, nil
  end
  return false, "Phase 1 approval was declined or cancelled"
end

local function action_approve_phase(args, ctx)
  require_initialized()
  if teamwork_state.phase == "execution" then
    local status = build_status()
    status.ok = true
    status.already_approved = true
    return status
  end
  if args.interactive == true then
    local approved, err = request_ui_approval(ctx)
    if not approved then
      error(err or "Phase 1 approval rejected")
    end
  end
  teamwork_state.phase = "execution"
  local approver = trim(args.approved_by)
  if approver == "" then
    approver = (type(ctx) == "table" and type(ctx.agent_id) == "string") and ctx.agent_id or "user"
  end
  teamwork_state.approved_by = approver
  persist_state()

  local status = build_status()
  status.ok = true
  return status
end

local function action_assign_files(args)
  require_execution_phase("assign_files")
  local agent_id = trim(args.agent_id)
  if agent_id == "" then
    error("teamwork action `assign_files` requires non-empty `agent_id`")
  end
  if type(args.files) ~= "table" or #args.files == 0 then
    error("teamwork action `assign_files` requires a non-empty `files` array")
  end

  local normalized = {}
  local seen_in_call = {}
  for i = 1, #args.files do
    local path, err = normalize_rel_path(args.files[i])
    if err ~= nil then
      error("teamwork action `assign_files`: " .. err)
    end
    local existing_owner = teamwork_state.file_owners[path]
    if existing_owner ~= nil and existing_owner ~= agent_id then
      error(
        "exclusive file ownership conflict: `"
          .. path
          .. "` is already owned by `"
          .. existing_owner
          .. "`"
      )
    end
    if not seen_in_call[path] then
      seen_in_call[path] = true
      normalized[#normalized + 1] = path
    end
  end

  if teamwork_state.ownership_by_agent[agent_id] == nil then
    teamwork_state.ownership_by_agent[agent_id] = {}
    teamwork_state.agent_order[#teamwork_state.agent_order + 1] = agent_id
  end
  local owned = teamwork_state.ownership_by_agent[agent_id]
  local owned_set = {}
  for i = 1, #owned do
    owned_set[owned[i]] = true
  end
  for i = 1, #normalized do
    local path = normalized[i]
    teamwork_state.file_owners[path] = agent_id
    if not owned_set[path] then
      owned_set[path] = true
      owned[#owned + 1] = path
    end
  end

  persist_state()
  return {
    ok = true,
    agent_id = agent_id,
    assigned = normalized,
    owned_files = list_copy(owned),
    scratch_dir = scratch_dir_for(agent_id),
    enforcement = ENFORCEMENT_NOTE,
  }
end

local function action_milestone(args, ctx)
  require_initialized()
  local name = trim(args.name)
  if name == "" then
    error("teamwork action `milestone` requires non-empty `name`")
  end
  local kind = trim(args.kind)
  if not VALID_MILESTONE_KINDS[kind] then
    error("teamwork action `milestone` requires `kind` in {request, plan, progress, milestone}")
  end
  if kind ~= "request" then
    require_execution_phase("milestone:" .. kind)
  end
  local content = args.content
  if type(content) ~= "string" or trim(content) == "" then
    error("teamwork action `milestone` requires non-empty `content`")
  end

  local author = trim(args.author)
  if author == "" then
    author = (type(ctx) == "table" and type(ctx.agent_id) == "string") and ctx.agent_id or "teamwork-orchestrator"
  end

  local metadata = {
    slug = teamwork_state.slug,
    project_dir = teamwork_state.project_dir,
    integrity_mode = teamwork_state.integrity_mode,
    phase = teamwork_state.phase,
    kind = kind,
  }
  if type(args.metadata) == "table" then
    for k, v in pairs(args.metadata) do
      metadata[k] = v
    end
  end

  local artifact = ctx.invoke("artifacts", "put", {
    scope_id = teamwork_state.scope_id,
    name = name,
    kind = kind,
    content = content,
    author = author,
    metadata = metadata,
  })

  local version = (type(artifact) == "table" and artifact.version) or 1
  local post = ctx.invoke("board", "post", {
    board_id = teamwork_state.board_id,
    sender = author,
    body = "[" .. kind .. "] " .. name .. " (v" .. tostring(version) .. "): " .. content,
    metadata = {
      kind = "teamwork_milestone",
      milestone_name = name,
      milestone_kind = kind,
      version = version,
      project_dir = teamwork_state.project_dir,
    },
  })

  record_milestone_name(name)
  persist_state()
  return {
    ok = true,
    artifact = artifact,
    post = post,
    milestones = list_copy(teamwork_state.milestones),
  }
end

local function sanitize_string_list(value)
  local out = {}
  if type(value) ~= "table" then
    return out
  end
  for i = 1, #value do
    local item = trim(value[i])
    if item ~= "" then
      out[#out + 1] = item
    end
  end
  return out
end

local function action_handoff(args, ctx)
  require_execution_phase("handoff")
  local summary = trim(args.summary)
  if summary == "" then
    error("teamwork action `handoff` requires non-empty `summary`")
  end

  local constraints = sanitize_string_list(args.constraints)
  local state_refs = sanitize_string_list(args.state_refs)
  local milestone_names = list_copy(teamwork_state.milestones)

  local metadata = {
    project_dir = teamwork_state.project_dir,
    integrity_mode = teamwork_state.integrity_mode,
    template = teamwork_state.template,
    phase = teamwork_state.phase,
    slug = teamwork_state.slug,
  }
  if type(args.metadata) == "table" then
    for k, v in pairs(args.metadata) do
      metadata[k] = v
    end
  end

  -- Omit empty array fields so Lua's empty-table-to-JSON-object conversion
  -- never turns an optional array into `{}`.
  local payload = {
    scope_id = teamwork_state.scope_id,
    summary = summary,
    board_id = teamwork_state.board_id,
    integrity_mode = teamwork_state.integrity_mode,
    project_dir = teamwork_state.project_dir,
    metadata = metadata,
  }
  if #constraints > 0 then
    payload.constraints = constraints
  end
  if #state_refs > 0 then
    payload.state_refs = state_refs
  end
  if #milestone_names > 0 then
    payload.milestone_names = milestone_names
  end
  local profile = trim(args.profile)
  if profile ~= "" then
    payload.profile = profile
  end

  local result = ctx.invoke("session_control", "handoff", payload)
  return {
    ok = true,
    handoff = result,
    payload = payload,
  }
end

local function is_write_capable_bash(command)
  if type(command) ~= "string" then
    return false, nil
  end
  -- Strip harmless stream duplications and arrow tokens before checking redirects.
  local cleaned = command
  cleaned = cleaned:gsub("%d*>&%d+", " ")
  cleaned = cleaned:gsub("->", " ")
  cleaned = cleaned:gsub("=>", " ")
  if cleaned:find(">>", 1, true) ~= nil or cleaned:find(">", 1, true) ~= nil then
    return true, "shell output redirection (`>` / `>>`)"
  end

  -- Prefix a space so Lua patterns (which have no `|` alternation) can match
  -- commands at start-of-line or after shell separators uniformly.
  local padded = " " .. cleaned
  local patterns = {
    { "[;&|%s]rm%s+", "rm" },
    { "[;&|%s]mv%s+", "mv" },
    { "[;&|%s]cp%s+", "cp" },
    { "[;&|%s]sed%s+%-i", "sed -i" },
    { "[;&|%s]sed%s+%-%-in%-place", "sed --in-place" },
    { "[;&|%s]perl%s+%-i", "perl -i" },
    { "[;&|%s]tee%s+", "tee" },
    { "[;&|%s]touch%s+", "touch" },
    { "[;&|%s]chmod%s+", "chmod" },
    { "[;&|%s]chown%s+", "chown" },
    { "[;&|%s]mkdir%s+", "mkdir" },
    { "[;&|%s]rmdir%s+", "rmdir" },
    { "[;&|%s]ln%s+", "ln" },
    { "[;&|%s]truncate%s+", "truncate" },
    { "[;&|%s]dd%s+", "dd" },
    { "[;&|%s]git%s+checkout", "git checkout" },
    { "[;&|%s]git%s+reset", "git reset" },
    { "[;&|%s]git%s+clean", "git clean" },
    { "[;&|%s]git%s+restore", "git restore" },
    { "[;&|%s]git%s+apply", "git apply" },
  }
  for i = 1, #patterns do
    if padded:match(patterns[i][1]) ~= nil then
      return true, patterns[i][2]
    end
  end
  return false, nil
end

local function extract_target_path(tool_name, arguments, annotations)
  if type(arguments) ~= "table" then
    return nil
  end
  if type(annotations) == "table" and type(annotations.path_arg) == "string" and trim(annotations.path_arg) ~= "" then
    local val = arguments[annotations.path_arg]
    if type(val) == "string" and trim(val) ~= "" then
      return val
    end
  end
  if type(arguments.path) == "string" and trim(arguments.path) ~= "" then
    return arguments.path
  end
  if type(arguments.file_path) == "string" and trim(arguments.file_path) ~= "" then
    return arguments.file_path
  end
  local _ = tool_name
  return nil
end

local function is_mutating_file_tool(tool_name, arguments, annotations)
  if type(annotations) == "table" and annotations.read_only_hint == true then
    return false
  end
  if tool_name == "read" or tool_name == "glob" or tool_name == "grep" then
    return false
  end
  if tool_name == "write" or tool_name == "edit" then
    return true
  end
  if type(annotations) == "table" and annotations.file_edit_hint == true then
    return true
  end
  return extract_target_path(tool_name, arguments, annotations) ~= nil
end

local function is_bash_tool(tool_name, annotations)
  if tool_name == "bash" then
    return true
  end
  return type(annotations) == "table"
    and type(annotations.shell_command_arg) == "string"
    and trim(annotations.shell_command_arg) ~= ""
end

local function format_command_summary()
  if not teamwork_state.initialized then
    return "Teamwork: not initialized.\nTool actions: init, approve_phase, assign_files, milestone, handoff, status, templates\nTemplates: "
      .. table.concat(TEMPLATE_ORDER, ", ")
      .. "\nIntegrity modes: development, demo, benchmark\nEnforcement: "
      .. ENFORCEMENT_NOTE
  end
  local st = build_status()
  return "Teamwork: "
    .. tostring(st.slug)
    .. " (phase: "
    .. tostring(st.phase)
    .. ", dir: "
    .. tostring(st.project_dir)
    .. ", board: "
    .. tostring(st.board_id)
    .. ")\nIntegrity mode: "
    .. tostring(st.integrity_mode)
    .. " | Template: "
    .. tostring(st.template)
    .. " | allow_worker_write_bash: "
    .. tostring(st.allow_worker_write_bash)
    .. "\nMilestones: "
    .. (#st.milestones > 0 and table.concat(st.milestones, ", ") or "none")
    .. "\nEnforcement: "
    .. ENFORCEMENT_NOTE
end

loom.register_command({
  name = "teamwork",
  description = "Show active Teamwork phase, project directory, ownership, milestones, and templates",
  argument_hint = "[status|templates]",
  execute = function(args)
    local sub = trim(args or "")
    if sub == "templates" then
      return loom.json.encode(action_templates())
    end
    return format_command_summary()
  end,
})

loom.register_tool({
  name = "teamwork",
  description = "Two-phase Teamwork orchestration tool managing project initialization, Phase 1 approval gate, exclusive file ownership, milestone artifacts, successor handoff, status, and templates.",
  scope = "main",
  execution_mode = "sequential",
  schema = {
    type = "object",
    properties = {
      action = {
        type = "string",
        enum = { "init", "approve_phase", "assign_files", "milestone", "handoff", "status", "templates" },
        description = "Teamwork action to execute.",
      },
      slug = { type = "string", description = "Safe project slug for `init`." },
      request = { type = "string", description = "Phase 1 interview brief for `init`." },
      integrity_mode = {
        type = "string",
        enum = { "development", "demo", "benchmark" },
        description = "Integrity mode for `init`.",
      },
      template = {
        type = "string",
        enum = { "default", "doc-review", "math-proof", "large-team" },
        description = "Template preset for `init`.",
      },
      allow_worker_write_bash = {
        type = "boolean",
        description = "Override write-capable bash restriction for owned-file workers.",
      },
      board_id = { type = "string", description = "Optional explicit board identifier for `init`." },
      scope_id = { type = "string", description = "Optional explicit artifact scope identifier for `init`." },
      interactive = { type = "boolean", description = "Request interactive UI approval for `approve_phase`." },
      approved_by = { type = "string", description = "Optional approver label for `approve_phase`." },
      agent_id = { type = "string", description = "Worker agent id for `assign_files`." },
      files = {
        type = "array",
        items = { type = "string" },
        description = "Exclusive file paths to assign for `assign_files`.",
      },
      name = { type = "string", description = "Artifact name for `milestone`." },
      kind = {
        type = "string",
        enum = { "request", "plan", "progress", "milestone" },
        description = "Artifact kind for `milestone`.",
      },
      content = { type = "string", description = "Artifact body content for `milestone`." },
      author = { type = "string", description = "Optional author for `milestone`." },
      summary = { type = "string", description = "Handoff summary for `handoff`." },
      constraints = {
        type = "array",
        items = { type = "string" },
        description = "Constraints preserved in `handoff`.",
      },
      state_refs = {
        type = "array",
        items = { type = "string" },
        description = "State references preserved in `handoff`.",
      },
      profile = { type = "string", description = "Optional successor profile for `handoff`." },
      metadata = { type = "object", description = "Optional extra metadata object." },
    },
    required = { "action" },
    additionalProperties = false,
  },
  execute = function(args, ctx)
    local action = (type(args) == "table") and trim(args.action) or ""
    if action == "init" then
      return loom.json.encode(action_init(args, ctx))
    elseif action == "approve_phase" then
      return loom.json.encode(action_approve_phase(args, ctx))
    elseif action == "assign_files" then
      return loom.json.encode(action_assign_files(args))
    elseif action == "milestone" then
      return loom.json.encode(action_milestone(args, ctx))
    elseif action == "handoff" then
      return loom.json.encode(action_handoff(args, ctx))
    elseif action == "status" then
      return loom.json.encode(build_status())
    elseif action == "templates" then
      return loom.json.encode(action_templates())
    end
    error("unknown teamwork action `" .. action .. "` (expected init, approve_phase, assign_files, milestone, handoff, status, or templates)")
  end,
})

loom.on("before_tool_call", function(event, ctx)
  if not teamwork_state.initialized or type(event) ~= "table" then
    return nil
  end
  local tool_name = trim(event.tool_name)
  local arguments = (type(event.arguments) == "table") and event.arguments or {}
  local annotations = (type(event.annotations) == "table") and event.annotations or {}
  local agent_id = (type(ctx) == "table" and type(ctx.agent_id) == "string") and trim(ctx.agent_id) or ""
  local is_owned_worker = (agent_id ~= "" and teamwork_state.ownership_by_agent[agent_id] ~= nil)

  if is_bash_tool(tool_name, annotations) then
    if is_owned_worker and not teamwork_state.allow_worker_write_bash then
      local cmd_arg = (type(annotations.shell_command_arg) == "string" and trim(annotations.shell_command_arg) ~= "")
        and annotations.shell_command_arg
        or "command"
      local command = arguments[cmd_arg]
      local is_write, reason = is_write_capable_bash(command)
      if is_write then
        return {
          decision = "deny",
          reason = "teamwork denied write-capable bash command ("
            .. tostring(reason)
            .. ") for owned-file worker `"
            .. agent_id
            .. "` ("
            .. ENFORCEMENT_NOTE
            .. ")",
        }
      end
    end
    return nil
  end

  if is_mutating_file_tool(tool_name, arguments, annotations) then
    local raw_path = extract_target_path(tool_name, arguments, annotations)
    if raw_path == nil then
      return nil
    end
    local norm_path, path_err = normalize_rel_path(raw_path)
    if path_err ~= nil then
      if is_owned_worker then
        return {
          decision = "deny",
          reason = "teamwork denied invalid target path for worker `"
            .. agent_id
            .. "`: "
            .. path_err
            .. " ("
            .. ENFORCEMENT_NOTE
            .. ")",
        }
      end
      return nil
    end

    local owner = teamwork_state.file_owners[norm_path]
    local caller_scratch = (agent_id ~= "") and scratch_dir_for(agent_id) or nil
    if caller_scratch ~= nil and is_inside_dir(norm_path, caller_scratch) then
      return nil
    end
    if owner ~= nil and owner == agent_id then
      return nil
    end
    if owner ~= nil and owner ~= agent_id then
      return {
        decision = "deny",
        reason = "teamwork denied write to `"
          .. norm_path
          .. "`: exclusively owned by `"
          .. owner
          .. "` (caller: `"
          .. agent_id
          .. "`; "
          .. ENFORCEMENT_NOTE
          .. ")",
      }
    end
    if is_owned_worker then
      return {
        decision = "deny",
        reason = "teamwork denied write to unowned path `"
          .. norm_path
          .. "` by worker `"
          .. agent_id
          .. "` (allowed: assigned files or `"
          .. tostring(caller_scratch)
          .. "`; "
          .. ENFORCEMENT_NOTE
          .. ")",
      }
    end
  end

  return nil
end)
