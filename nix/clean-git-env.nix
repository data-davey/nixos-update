''
  # The CLI rejects Git overrides.
  # Keep checkout settings out of test fixtures.
  for gitVariable in "''${!GIT_@}"; do
    unset "$gitVariable"
  done
''
