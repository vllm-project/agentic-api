-- Responses are scoped to the tenant that created them. Rows written before tenant scoping, and rows whose
-- conversation predates it, record no owner; assign them to the default tenant so shared-key deployments keep access.
-- An operator reassigns a pre-upgrade OIDC principal's responses with `agentic-server reassign-tenant` (see
-- docs/deploying/kubernetes.md); every new row records its owner.
UPDATE responses SET tenant_id = 'default_tenant' WHERE tenant_id IS NULL;
