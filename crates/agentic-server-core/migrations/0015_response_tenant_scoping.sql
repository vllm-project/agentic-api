-- Responses are scoped to the tenant that created them. Rows written before tenant scoping, and rows whose
-- conversation predates it, share the default tenant; every new row records its owner.
UPDATE responses SET tenant_id = 'default_tenant' WHERE tenant_id IS NULL;
