"""A key for the tests to sign with, made in an emulator of S3 (moto) that
then checks every request's signature against it.

    INITIAL_NO_AUTH_ACTION_COUNT=3 moto_server -H 127.0.0.1 -p 5555 &
    python3 server/tests/common/store_key.py http://127.0.0.1:5555

The emulator lets the first three requests through unsigned, which are
the three below, and prints the key as lines of an environment file. See
the continuous build's step "With objects, against an emulator of S3".
"""
import boto3, json, sys
iam = boto3.client("iam", endpoint_url=sys.argv[1], region_name="us-east-1", aws_access_key_id="setup", aws_secret_access_key="setup")
iam.create_user(UserName="tests")
iam.put_user_policy(UserName="tests", PolicyName="objects", PolicyDocument=json.dumps({"Version": "2012-10-17", "Statement": [{"Effect": "Allow", "Action": "s3:*", "Resource": "*"}]}))
key = iam.create_access_key(UserName="tests")["AccessKey"]
print(f"AWS_ACCESS_KEY_ID={key['AccessKeyId']}")
print(f"AWS_SECRET_ACCESS_KEY={key['SecretAccessKey']}")
