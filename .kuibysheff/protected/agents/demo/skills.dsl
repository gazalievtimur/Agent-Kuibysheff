skill "workspace" {
  policy: "Read inputs, write deliverables, and run commands only through the sandboxed home tools."
  allowed_tools: ["home.list", "home.read", "home.write", "home.run"]
}

skill "research" {
  policy: "Use configured read-only MCP research tools when the task requires repository context."
  allowed_tools: [
    "local_tools.search_docs", "local_tools.read_file",
    "code-index.find_path", "code-index.find_symbol",
    "code-index.get_call_tree", "code-index.get_callees", "code-index.get_callers",
    "code-index.get_class", "code-index.get_file_summary", "code-index.get_function",
    "code-index.get_imports", "code-index.get_stats", "code-index.grep_body",
    "code-index.grep_code", "code-index.grep_text", "code-index.health",
    "code-index.list_files", "code-index.read_file", "code-index.search_class",
    "code-index.search_function", "code-index.search_text", "code-index.stat_file"
  ]
}
