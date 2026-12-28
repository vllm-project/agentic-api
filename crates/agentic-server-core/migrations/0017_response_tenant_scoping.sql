-- Responses are scoped to the tenant that created them. Rows written before tenant scoping record no owner; assign them
-- to the default tenant so shared-key deployments keep access. Conversations created through the HTTP routes before
-- tenant scoping was enforced were stored under the default tenant as well. An operator reassigns a pre-upgrade OIDC
-- principal's responses and conversations with `agentic-server reassign-tenant` (`--response-id` or
-- `--conversation-id`; see docs/deploying/kubernetes.md); every new row records its owner.
UPDATE responses SET tenant_id = 'default_tenant' WHERE tenant_id IS NULL;
