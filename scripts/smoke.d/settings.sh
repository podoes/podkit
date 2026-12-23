# Smoke sections for the settings area; sourced by scripts/ui-smoke.sh (see its header).
section_members() {
	expect_page "/teams/$TEAM/members" "Members"
	expect_page "/teams/$TEAM/members" "Roles"
	# The sign-up page answers 200 while registration is allowed and 403
	# with its own message when it is not; anything else is a bug.
	local got
	got="$(curl -sS -o "$BODY" -w '%{http_code}' "$URL/register")" ||
		fail "GET $URL/register: request failed"
	case "$got" in
	200) grep -qF "Create account" "$BODY" || fail "GET $URL/register: missing text: Create account" ;;
	403) grep -qF "Registration is closed" "$BODY" || fail "GET $URL/register: missing text: Registration is closed" ;;
	*) fail "GET $URL/register: status $got, wanted 200 or 403" ;;
	esac
	echo "ok   GET /register ($got)"
	expect_page "/teams/0/members" "Not found" 404
}

# Remove a member: their token and their way in stop, their other teams stay, the page lists the
# tokens an Owner can revoke. The person comes in by an invite, which works whatever REGISTRATION says.
section_members_remove() {
	local email="smoke-rm-$$-$(date +%s)@example.com" pass="smoke-correct-horse-9" invite link member_token member_id
	local made secret tid other code
	invite="$(api POST "/api/v1/teams/$TEAM/invites" "$(jq -n --arg e "$email" '{email: $e, role_id: 2}')")"
	link="$(jq -er '.link // empty' <<<"$invite")" ||
		fail "the invite for $email was emailed; the smoke needs its link (unset the team's SMTP relay)"
	curl -sS -f -o /dev/null -X POST -H 'Content-Type: application/json' \
		-d "$(jq -n --arg e "$email" --arg p "$pass" --arg i "${link##*/}" '{name: "Smoke removed", email: $e, password: $p, invite: $i}')" \
		"$URL/api/v1/auth/register" || fail "sign up with the invite for $email"
	member_token="$(curl -sS -f -X POST -H 'Content-Type: application/json' \
		-d "$(jq -n --arg e "$email" --arg p "$pass" '{email: $e, password: $p}')" "$URL/api/v1/auth/login" | jq -er .token)" ||
		fail "sign in as $email"
	member_id="$(api GET "/api/v1/teams/$TEAM/members" | jq -er --arg e "$email" '.[] | select(.email == $e) | .user_id')"
	made="$(curl -sS -f -X POST -H "Authorization: Bearer $member_token" -H 'Content-Type: application/json' \
		-d '{"name":"smoke-member","scopes":["read"]}' "$URL/api/v1/teams/$TEAM/api-tokens")" || fail "the member made no token"
	secret="$(jq -er .secret <<<"$made")"
	tid="$(jq -er .id <<<"$made")"
	# The Owner sees the token on the page and in the API, never its secret.
	expect_page "/teams/$TEAM/members" "smoke-member"
	expect_absent "$secret"
	api GET "/api/v1/teams/$TEAM/members/$member_id/api-tokens" | jq -e --argjson id "$tid" 'map(.id) | index($id) != null' >/dev/null ||
		fail "the Owner's list of the member's tokens lacks token $tid"
	# The member's own token cannot remove anyone or list tokens: a read token is 403.
	code="$(curl -sS -o /dev/null -w '%{http_code}' -X DELETE -H "Authorization: Bearer $secret" \
		"$URL/api/v1/teams/$TEAM/members/$member_id")"
	[[ "$code" == 403 ]] || fail "a read token removing a member: status $code, wanted 403"
	# Removed from the dashboard, as the Owner would.
	ui_post "/teams/$TEAM/members/remove" "$(jq -n --arg t "$member_id" --arg e "$email" '{target: $t, confirm: $e}')"
	expect_body "Member removed" "removing the member"
	code="$(curl -sS -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $secret" "$URL/api/v1/teams")"
	[[ "$code" == 401 ]] || fail "the removed member's token: status $code, wanted 401"
	code="$(curl -sS -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $member_token" "$URL/api/v1/teams/$TEAM/projects")"
	[[ "$code" == 404 ]] || fail "the removed member's session on the team: status $code, wanted 404"
	other="$(curl -sS -f -H "Authorization: Bearer $member_token" "$URL/api/v1/teams" | jq 'length')"
	[[ "$other" == 0 ]] || fail "the removed member's other teams: $other, wanted 0 (they had none)"
	code="$(curl -sS -o /dev/null -w '%{http_code}' -X DELETE -H "Authorization: Bearer $TOKEN" "$URL/api/v1/teams/$TEAM/members/$member_id")"
	[[ "$code" == 404 ]] || fail "removing them twice: status $code, wanted 404"
	# What is left of them is an account in no team; the administrator's smoke account deletes it.
	curl -sS -o /dev/null -X DELETE -H "Authorization: Bearer $TOKEN" "$URL/api/v1/instance/users/$member_id" || true
	echo "ok   member $member_id: token 401, session 404, second removal 404"
}

# The settings sidebar, the sign-in page and the error pages.
section_settings() {
	expect_page "/teams/$TEAM/settings" 'aria-label="Settings sections"'
	expect_page "/teams/$TEAM/members" "Add a member"
	expect_page "/teams/$TEAM/cloudflare" 'aria-label="Settings sections"'
	expect_page "/teams/$TEAM/settings/appearance" 'class="ui-theme-opts"'
	expect_page "/teams/$TEAM/projects" 'class="ui-tabbar"'
	# A page that does not exist is a 404 inside the frame, with its own heading.
	expect_page "/teams/$TEAM/projects/0" "This page isn’t here" 404
	# Signed out, the sign-in page stands on its own, outside the frame.
	local got
	got="$(curl -sS -o "$BODY" -w '%{http_code}' "$URL/login")"
	[[ "$got" == 200 ]] || fail "GET $URL/login: status $got"
	grep -qF 'class="ui-auth"' "$BODY" || fail "GET /login: not the sign-in page"
	echo "ok   GET /login (200, sign-in)"
	expect_page "/teams/new" "_slugEdited"
}
