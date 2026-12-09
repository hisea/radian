# The full arm: every built-in tool the agent has (`--tools all`; `radian exec` alone mounts the core set).
agent = radian
provider = opencode-go
model = deepseek-v4.1-flash
extra = --tools all --profile full --approval auto
