use super::*;

#[test]
fn reconfigure_clears_hosted_overrides_before_using_new_keys() {
    let client = HttpHostedClient::default();
    let endpoint = "https://override.test/";
    for (url, key) in [(Some(endpoint), "old"), (None, "new")] {
        let secret = Some(SecretValue::new(key));
        client.configure(HostedConfig {
            you_endpoint: DEFAULT_YOU_ENDPOINT.to_owned(),
            you_api_key: None,
            brave_endpoint: url.map(str::to_owned),
            brave_api_key: secret.clone(),
            tavily_endpoint: url.map(str::to_owned),
            tavily_api_key: secret.clone(),
            firecrawl_endpoint: url.map(str::to_owned),
            firecrawl_api_key: secret.clone(),
            options: ProviderOptions::default(),
        });
        let current = client.config.lock().expect("config");
        for (actual, credential, default_url) in [
            (
                &current.brave_endpoint,
                &current.brave_api_key,
                DEFAULT_BRAVE_ENDPOINT,
            ),
            (
                &current.tavily_endpoint,
                &current.tavily_api_key,
                DEFAULT_TAVILY_ENDPOINT,
            ),
            (
                &current.firecrawl_endpoint,
                &current.firecrawl_api_key,
                DEFAULT_FIRECRAWL_ENDPOINT,
            ),
        ] {
            assert_eq!(actual, url.unwrap_or(default_url));
            assert!(credential == &secret);
        }
    }
}
