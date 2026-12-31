"""Built-in Weld rules defined with the exact same rule() and ctx.actions API as user rules."""

def _export_file_impl(ctx):
    src = ctx.attrs.src
    if ctx.attrs.out != None or ctx.attrs.mode == "copy":
        out_name = ctx.attrs.out if ctx.attrs.out != None else src.basename
        artifact = ctx.actions.copy_file(out_name, src)
    else:
        artifact = src
    providers = [DefaultInfo(default_output = artifact)]
    if ctx.attrs.executable:
        providers.append(RunInfo(args = cmd_args(artifact)))
    return providers

export_file = rule(
    impl = _export_file_impl,
    attrs = {
        "src": attrs.source(),
        "out": attrs.option(attrs.string(), default = None),
        "mode": attrs.string(default = "reference"),
        "executable": attrs.bool(default = False),
    },
)

def _filegroup_impl(ctx):
    collected = []
    seen = {}
    for src in ctx.attrs.srcs:
        if src not in seen:
            seen[src] = True
            collected.append(src)
    for dep in ctx.attrs.deps:
        for out in dep[DefaultInfo].default_outputs:
            if out not in seen:
                seen[out] = True
                collected.append(out)
    return [DefaultInfo(default_outputs = collected)]

filegroup = rule(
    impl = _filegroup_impl,
    attrs = {
        "srcs": attrs.list(attrs.source(), default = []),
        "deps": attrs.list(attrs.dep(providers = [DefaultInfo]), default = []),
    },
)

def _alias_impl(ctx):
    return ctx.attrs.actual.providers

alias = rule(
    impl = _alias_impl,
    attrs = {
        "actual": attrs.dep(),
    },
)

def _genrule_impl(ctx):
    raw_out = ctx.attrs.out
    raw_outs = ctx.attrs.outs
    declared_map = {}
    ordered_outs = []
    sub_targets = {}
    if raw_out != None and raw_outs != None:
        fail("genrule cannot specify both 'out' and 'outs'")
    if raw_out != None:
        art = ctx.actions.declare_output(raw_out)
        declared_map[raw_out] = art
        ordered_outs.append(art)
    elif type(raw_outs) == "dict":
        if len(raw_outs) == 0:
            fail("genrule requires at least one output")
        for key, path in raw_outs.items():
            art = ctx.actions.declare_output(path)
            declared_map[key] = art
            declared_map[path] = art
            ordered_outs.append(art)
            sub_targets[key] = [DefaultInfo(default_output = art)]
    elif type(raw_outs) == "list":
        if len(raw_outs) == 0:
            fail("genrule requires at least one output")
        for path in raw_outs:
            art = ctx.actions.declare_output(path)
            declared_map[path] = art
            ordered_outs.append(art)
            sub_targets[path] = [DefaultInfo(default_output = art)]
    else:
        fail("genrule requires 'out' or 'outs'")
    resolved_tools = getattr(ctx.attrs, "_resolved_tools", [])
    all_tools = ctx.attrs.tools + resolved_tools
    cmd = ctx._expand_cmd(
        ctx.attrs.cmd,
        srcs = ctx.attrs.srcs,
        deps = ctx.attrs.deps,
        tools = all_tools,
        outs = declared_map,
        ordered_outs = ordered_outs,
    )
    env = ctx._expand_env(
        ctx.attrs.env,
        srcs = ctx.attrs.srcs,
        deps = ctx.attrs.deps,
        tools = all_tools,
        outs = declared_map,
        ordered_outs = ordered_outs,
    )
    ctx.actions.run(cmd, env = env, category = "genrule", identifier = ctx.label.name)
    default_out = ordered_outs[0] if len(ordered_outs) == 1 else None
    providers = [DefaultInfo(default_output = default_out, default_outputs = ordered_outs, sub_targets = sub_targets)]
    if ctx.attrs.executable:
        providers.append(RunInfo(args = cmd_args(ordered_outs[0])))
    return providers

genrule = rule(
    impl = _genrule_impl,
    attrs = {
        "srcs": attrs.list(attrs.source(), default = []),
        "deps": attrs.list(attrs.dep(providers = [DefaultInfo]), default = []),
        "tools": attrs.list(attrs.one_of(attrs.dep(), attrs.source(), attrs.string()), default = []),
        "out": attrs.option(attrs.string(), default = None),
        "outs": attrs.option(attrs.one_of(attrs.list(attrs.string()), attrs.dict(attrs.string(), attrs.string())), default = None),
        "cmd": attrs.one_of(attrs.list(attrs.string()), attrs.string()),
        "env": attrs.dict(attrs.string(), attrs.string(), default = {}),
        "executable": attrs.bool(default = False),
    },
)

def _http_file_impl(ctx):
    out_name = ctx.attrs.out if ctx.attrs.out != None else ctx.label.name
    output = ctx.actions.declare_output(out_name)
    ctx.actions.download_file(
        output,
        urls = ctx.attrs.urls,
        sha256 = ctx.attrs.sha256,
        size_bytes = ctx.attrs.size_bytes,
        is_executable = ctx.attrs.executable,
    )
    providers = [DefaultInfo(default_output = output)]
    if ctx.attrs.executable:
        providers.append(RunInfo(args = cmd_args(output)))
    return providers

http_file = rule(
    impl = _http_file_impl,
    attrs = {
        "urls": attrs.list(attrs.string()),
        "sha256": attrs.string(),
        "out": attrs.option(attrs.string(), default = None),
        "size_bytes": attrs.option(attrs.int(), default = None),
        "executable": attrs.bool(default = False),
    },
)

def _http_archive_impl(ctx):
    archive = ctx.actions.declare_output(ctx.label.name + ".archive")
    ctx.actions.download_file(
        archive,
        urls = ctx.attrs.urls,
        sha256 = ctx.attrs.sha256,
        size_bytes = ctx.attrs.size_bytes,
    )
    extracted = ctx.actions.declare_output(ctx.label.name, dir = True)
    ctx.actions.extract_archive(
        extracted,
        archive,
        strip_prefix = ctx.attrs.strip_prefix,
        format = ctx.attrs.format,
    )
    sub_targets = {}
    for sub in ctx.attrs.sub_targets:
        sub_targets[sub] = [DefaultInfo(default_output = extracted.project(sub))]
    return [DefaultInfo(default_output = extracted, sub_targets = sub_targets)]

http_archive = rule(
    impl = _http_archive_impl,
    attrs = {
        "urls": attrs.list(attrs.string()),
        "sha256": attrs.string(),
        "size_bytes": attrs.option(attrs.int(), default = None),
        "strip_prefix": attrs.string(default = ""),
        "format": attrs.option(attrs.string(), default = None),
        "sub_targets": attrs.list(attrs.string(), default = []),
    },
)

def _test_rule_impl(ctx):
    if ctx.attrs.cmd != None:
        raw_cmd = ctx.attrs.cmd
    elif ctx.attrs.tool != None:
        raw_cmd = [ctx.attrs.tool] + ctx.attrs.args
    else:
        fail("test_rule requires 'cmd' or 'tool'")
    resolved_tools = getattr(ctx.attrs, "_resolved_tools", [])
    all_tools = ctx.attrs.tools + resolved_tools
    command = ctx._expand_cmd(
        raw_cmd,
        srcs = ctx.attrs.srcs,
        deps = ctx.attrs.deps,
        tools = all_tools,
        outs = {},
        ordered_outs = [],
    )
    env = ctx._expand_env(
        ctx.attrs.env,
        srcs = ctx.attrs.srcs,
        deps = ctx.attrs.deps,
        tools = all_tools,
        outs = {},
        ordered_outs = [],
    )
    return [
        DefaultInfo(),
        TestInfo(
            name = ctx.label.name,
            command = command,
            env = env,
            discover = False,
            batch = False,
            run_from_project_root = False,
            type = "weld",
        ),
    ]

test_rule = rule(
    impl = _test_rule_impl,
    attrs = {
        "cmd": attrs.option(attrs.one_of(attrs.list(attrs.string()), attrs.string()), default = None),
        "tool": attrs.option(attrs.string(), default = None),
        "args": attrs.list(attrs.string(), default = []),
        "srcs": attrs.list(attrs.source(), default = []),
        "deps": attrs.list(attrs.dep(providers = [DefaultInfo]), default = []),
        "tools": attrs.list(attrs.one_of(attrs.dep(), attrs.source(), attrs.string()), default = []),
        "env": attrs.dict(attrs.string(), attrs.string(), default = {}),
    },
    is_test = True,
)

def _mapped_test_rule_impl(ctx):
    if ctx.attrs.max_batch_size < 0:
        fail("mapped_test_rule max_batch_size cannot be negative")
    if ctx.attrs.discover_cmd != None:
        raw_discover = ctx.attrs.discover_cmd
    elif ctx.attrs.discover_tool != None:
        raw_discover = [ctx.attrs.discover_tool] + ctx.attrs.discover_args
    else:
        fail("mapped_test_rule requires 'discover_cmd' or 'discover_tool'")
    if ctx.attrs.run_cmd != None:
        raw_run = ctx.attrs.run_cmd
    elif ctx.attrs.run_tool != None:
        raw_run = [ctx.attrs.run_tool] + ctx.attrs.run_args
    else:
        fail("mapped_test_rule requires 'run_cmd' or 'run_tool'")
    covered = ctx.attrs.fingerprint_covered_srcs
    if type(covered) == "list":
        src_paths = {src.short_path: True for src in ctx.attrs.srcs}
        for item in covered:
            if item.short_path not in src_paths:
                fail("fingerprint_covered_srcs entry '{}' must also appear in srcs".format(item.short_path))
        covered_artifacts = covered
    elif covered:
        covered_artifacts = ctx.attrs.srcs
    else:
        covered_artifacts = []
    resolved_tools = getattr(ctx.attrs, "_resolved_tools", [])
    all_tools = ctx.attrs.tools + resolved_tools
    discover = ctx._expand_cmd(
        raw_discover,
        srcs = ctx.attrs.srcs,
        deps = ctx.attrs.deps,
        tools = all_tools,
        outs = {},
        ordered_outs = [],
    )
    run_cmd = ctx._expand_cmd(
        raw_run,
        srcs = ctx.attrs.srcs,
        deps = ctx.attrs.deps,
        tools = all_tools,
        outs = {},
        ordered_outs = [],
    )
    env = ctx._expand_env(
        ctx.attrs.env,
        srcs = ctx.attrs.srcs,
        deps = ctx.attrs.deps,
        tools = all_tools,
        outs = {},
        ordered_outs = [],
    )
    all_inputs = list(ctx.attrs.srcs)
    for dep in ctx.attrs.deps:
        for out in dep[DefaultInfo].default_outputs:
            all_inputs.append(out)
    ctx.actions.map(
        name = "cases",
        discover = discover,
        run = run_cmd,
        env = env,
        inputs = all_inputs,
        fingerprint_covered_inputs = covered_artifacts,
        batch = ctx.attrs.batch,
        max_batch_size = ctx.attrs.max_batch_size,
        is_test = True,
    )
    return [
        DefaultInfo(),
        TestInfo(
            name = ctx.label.name,
            command = run_cmd,
            env = env,
            discover = True,
            batch = ctx.attrs.batch,
            run_from_project_root = False,
            type = "weld_mapped",
        ),
    ]

mapped_test_rule = rule(
    impl = _mapped_test_rule_impl,
    attrs = {
        "discover_cmd": attrs.option(attrs.one_of(attrs.list(attrs.string()), attrs.string()), default = None),
        "run_cmd": attrs.option(attrs.one_of(attrs.list(attrs.string()), attrs.string()), default = None),
        "discover_tool": attrs.option(attrs.string(), default = None),
        "run_tool": attrs.option(attrs.string(), default = None),
        "discover_args": attrs.list(attrs.string(), default = []),
        "run_args": attrs.list(attrs.string(), default = []),
        "srcs": attrs.list(attrs.source(), default = []),
        "deps": attrs.list(attrs.dep(providers = [DefaultInfo]), default = []),
        "tools": attrs.list(attrs.one_of(attrs.dep(), attrs.source(), attrs.string()), default = []),
        "env": attrs.dict(attrs.string(), attrs.string(), default = {}),
        "batch": attrs.bool(default = True),
        "max_batch_size": attrs.int(default = 0),
        "fingerprint_covered_srcs": attrs.one_of(attrs.list(attrs.source()), attrs.bool(), default = []),
    },
    is_test = True,
)

def _test_suite_impl(ctx):
    labels = [test.label for test in ctx.attrs.tests]
    return [
        DefaultInfo(),
        TestInfo(
            name = ctx.label.name,
            suite_tests = labels,
            type = "suite",
        ),
    ]

test_suite = rule(
    impl = _test_suite_impl,
    attrs = {
        "tests": attrs.list(attrs.dep(providers = [TestInfo])),
    },
    is_test = True,
)

def _constraint_setting_impl(ctx):
    return [DefaultInfo(), ConstraintSettingInfo(label = ctx.label)]

constraint_setting = rule(
    impl = _constraint_setting_impl,
    attrs = {},
)

def _constraint_value_impl(ctx):
    return [
        DefaultInfo(),
        ConstraintValueInfo(
            label = ctx.label,
            setting = ctx.attrs.constraint_setting.label,
        ),
    ]

constraint_value = rule(
    impl = _constraint_value_impl,
    attrs = {
        "constraint_setting": attrs.dep(providers = [ConstraintSettingInfo]),
    },
)

def _config_setting_impl(ctx):
    constraints = [dep[ConstraintValueInfo].label for dep in ctx.attrs.constraint_values]
    return [
        DefaultInfo(),
        ConfigSettingInfo(
            constraint_values = constraints,
            values = ctx.attrs.values,
        ),
    ]

config_setting = rule(
    impl = _config_setting_impl,
    attrs = {
        "constraint_values": attrs.list(attrs.dep(providers = [ConstraintValueInfo]), default = []),
        "values": attrs.dict(attrs.string(), attrs.string(), default = {}),
    },
)

def _platform_impl(ctx):
    constraints = [dep[ConstraintValueInfo].label for dep in ctx.attrs.constraint_values]
    return [
        DefaultInfo(),
        PlatformInfo(constraints = constraints),
    ]

platform = rule(
    impl = _platform_impl,
    attrs = {
        "constraint_values": attrs.list(attrs.dep(providers = [ConstraintValueInfo]), default = []),
    },
)
